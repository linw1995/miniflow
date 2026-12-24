# Workflow definitions

## JSON format

Use version `2026-12-02` for new workflows. Each node has a unique nonblank `id`, a registered `kind`, optional
`config`, and optional `inputs`. Inputs reference producer outputs; `edges` declare execution prerequisites. An
`outputs` entry selects a node port and names the executable's JSON result. Version `2026-10-23` also supports
display-only [node clusters](#node-clusters).

The [conditional convergence example](../examples/exclusive-inputs.json) and the [basic
example](../examples/hello-workflow.json) use this format with annotated clusters. All supported versions use the same
input binding syntax; other features, such as node-success prerequisites, still depend on the scope version.

The root graph must specify `version`. An executable child may omit it to inherit the original root
version, including children loaded from another file. An explicit child version overrides that default
for that child only: a versionless grandchild still inherits the root version, not its immediate
parent's override. Invalid or null versions are rejected. `dependencies` may be omitted when empty;
provider dependencies are not inherited by this shorthand. Canonical serialization omits empty
`dependencies` and records each resolved child's effective version.

### Input references

Use the same `$ref` object as a [configuration reference](#configuration-templates) to name a source next to its consumer input:

```json
{
  "id": "print",
  "kind": "example.print",
  "inputs": {
    "text": {"$ref": "read.text"}
  }
}
```

The kind above is illustrative. This reference binds `read.text` to `print.text` and establishes the scheduling
dependency. It needs no additional execution edge. An input selects a whole output, preserving sharing, types, and
secret metadata. Nonempty JSON Pointer paths, `$template`, and literals are not port connections. Use a transformation
node to select fields or construct a new value. In provider `config`, a reference reads context and does **not**
establish a scheduling dependency. `mf run ./runner --preview` shows ordinary input bindings as data edges and
each exclusive candidate as an exclusive edge. The default view can bundle or hide redundant connections; press
`e` to cycle to [Ports](observability.md#graph-presentation) for every port mapping. A configuration reference adds no line.

Node and port names can both contain dots. Structural planning runs before provider ports are known, so the reference
must have exactly one matching `node.` prefix in its scope (including implicit scope sources), with a nonempty port
after it. For example, `a.b.result` is ambiguous if the scope contains both `a` and `a.b`; rename one before migrating.

Input names must match the provider's ports. Duplicate keys, unknown fields, null bindings, and mixed binding variants
fail. A connected optional input still skips its consumer when its source skips. Unbound inputs keep their existing
required, optional, and startup parameter rules. Loop and Iteration bodies are complete Flow definitions
with an optional version override, independent dependency declarations, and local `flows` aliases, subject to their scope and
message-domain restrictions. Source-file aliases used by a nested Call belong to its containing Flow,
not an outer body's table.

### Implicit scope sources

Scope values are available without declaring a source node in `nodes`:

| Reference source | Declared by | Available values |
| --- | --- | --- |
| `%root` | The Flow's definition-level `variables` | That invocation's mutable variables |
| `%portal` | The Flow's definition-level [`portals`](#portals) | Read-only values supplied by the host, or local defaults |
| `%loop` | The enclosing `loop.run` node's `config.variables` and `config.inputs` | Loop variables, read-only inputs, and `index` |
| `%iteration` | The enclosing `builtin.iteration` node | Current `item`, `key`, `index`, and read-only `config.inputs` |

For example, `{"$ref": "%loop.count"}` reads a Loop variable directly;
there is no `%loop` node to declare first. Workflow outputs continue to name `node` and `port` separately.
`workflow.assign` likewise needs only its target `config.variable` and a `value` input, not a variable
source declaration. A reader requiring an updated value still needs the assignment's `done` dependency.

Do not add nodes with these reserved IDs or their internal source kinds (`%root`, `%portal`, `%loop`, or
`builtin.iteration_input`); authored declarations are rejected. The compiler supplies internal source
instructions in compiled graphs. These instructions are an implementation detail, not an authoring step.

## Reusable Flows

Version `2026-10-25` adds `workflow.call`, supplied by `mfn-core`. Declare reusable
sources in `flows`; Cargo node packages remain in `dependencies`:

```json
{
  "flows": {
    "normalize": { "path": "./flows/normalize.json" },
    "title": { "builtin": "mf-chat.chat-title" }
  },
  "nodes": [
    {
      "id": "normalize",
      "kind": "workflow.call",
      "config": { "flow": "normalize" },
      "inputs": {
        "input.text": {"$ref": "read.text"}
      }
    }
  ]
}
```

The snippet omits the surrounding graph. Each source accepts exactly one `path` or `builtin`.
Paths resolve relative to their owning canonical definition file. Sources can call other sources;
recursive references and more than sixteen nested calls fail. The combined Call/Loop/Iteration
container depth is bounded at twenty. The compiler freezes resolved bodies in the executable; running,
inspecting, and isolating a compiled call do not require the original JSON files.

Call bodies use the same receiving-field contract as other nodes. An explicit `config.body` can contain
a full Flow definition or a declared source such as `{"path": "./normalize.json"}`,
`{"builtin": "package.normalize"}`, or `{"definition": <WorkflowDefinition>}`. The required `flow`
string remains the named selector or host-binding label; an explicit non-null body takes precedence
over alias lookup. Resolution requires the selected Call provider to declare `body`, and freezes the
result directly in `config.body`. The old resolved `config.definition` field is not supported.

A call exposes the child startup interface using qualified port names such as `input.text`, and
exposes its selected outputs using `outputs.name`. These names form the reusable Flow's public
contract. Input and output types are checked during preparation. Explicit call inputs override child
environment bindings and defaults. A connected skipped producer skips the call, even when that input
has a default. Child optional outputs retain normal skipped-port semantics. Shared values and secret
markers cross the boundary without JSON conversion. Configuration references stay local to each graph.

Calls have isolated input bindings, outputs, and Loop state. They share cancellation, bounded workers,
and future driving. Provider failures retain their typed error
chains with call context. Children cannot consume stdin. Calls inside an Iteration body may expose
finite TaskStream ports, but cannot hide another Loop or Iteration.

With parent version `2026-10-28`, a call also exposes the child's selected TaskStream outputs under
their public names. Ordinary outputs remain terminal ports; incremental outputs remain separate
stream ports. Nested calls and exported Loop streams compose through these same public interfaces,
without an additional export map on the call. A child may declare its stream interface using an
earlier workflow version; the caller must support child streams.

Connected calls forward increments with backpressure, cancellation, snapshots, and typed error chains.
A callable body can also **consume** stream ports using ordinary node-local `inputs` or output-gated `edges`.
For example, connect a producer's `delta` to `builtin.batch.item`, then `builtin.batch.items` to
`builtin.identity.input`. Selecting the identity's `value` exports one batch per emission, even though
Identity is an ordinary Task. Selecting the producer's terminal `total` returns one value **after**
the child finishes, including downstream processing and the nonempty tail. An error while draining
prevents that terminal result; already delivered batches are provisional.

Internal stream edges and Event/Stream operators use the same message-domain scheduler and resource
limits as a root streaming graph. Each invocation has fresh stateful operators. Ports selected from one
emitted frame travel together; ports from other domains are absent from that packet. Joining independent
message domains (including a startup value and an emission) is still invalid. Without an external
subscriber the graph still drives its internal consumers. A body that only forwards TaskStream ports
keeps its synchronous fast path and need not produce unobserved increments.

All referenced providers join the root dependency build and adjacent lock. Each child's provider paths
resolve against its own file. Compatible declarations of the same package combine features and default
features; different source declarations fail explicitly. Built-ins use matching caller-selected provider
packages when available and retain the Flow provider's declared requirements otherwise. In a development
checkout, declare the built-in's local providers explicitly, as in the nested title example.

Built-in names use `<package>.<flow>` to avoid collisions across providers, and lookup matches the
complete qualified name. `register_builtin_flow!` captures the provider's Cargo package automatically,
and the registry qualifies each local Flow name. The compiler resolves this generic
catalog without owning application definitions. `mf-chat` owns `workflows/title.json` and registers
`mf-chat.chat-title`; the CLI already links that provider. Custom hosts must link the provider before source
resolution. Standalone runners contain the expanded graph and need only its node packages.

The built-in `mf-chat.chat-title` Flow takes `params.prompt`, `params.text`, `params.status`, `params.context`,
`params.model`, `params.base_url`, and `params.api_key`. It checks the title policy in `context.title`,
captures provider failures, and returns optional `title` and required `usages`. An ineligible call
returns no title and an empty usage list; a failed provider attempt retains its usage without a title.
The [nested chat example](../examples/chat-nested-title-flow.json) combines the returned usage with the
conversation call and streams only the primary answer. The older flat title example remains available
for inspecting the equivalent composition.

`mf-chat` also owns `workflows/compact.json` and registers `mf-chat.chat-compact` (backed by internal
helper Flows `mf-chat.chat-compact-run`, `mf-chat.chat-compact-plan`, and
`mf-chat.chat-compact-summarize`). It takes `params.messages`,
optional `params.append_messages` (default `[]`), `params.usages` (default `[]`), `params.compaction`
(a flat policy object with defaults `enabled` `true`, `context_window` `128000`,
`reserve_tokens` `16384`, `keep_recent_tokens` `20000`, and `custom_instructions` `""`),
`params.force` (default `false`), `params.model`, `params.base_url`, and `params.api_key`. It returns `status` (`"skipped"`, `"succeeded"`, or `"failed"`), `compacted`,
`messages`, `summary`, `usages`, `tokens_before`, `read_files`, `modified_files`, `error`, and `blocking_error`.
For example, `"params.compaction": {"enabled": false}` disables automatic compaction for a direct
invocation. Omitting the policy uses the defaults above, even if the host installed a `compaction` portal. When disabled and not forced, the Flow bypasses transcript
scanning and forwards `params.messages` unchanged when `append_messages` is empty.
When compaction runs, it keeps leading system messages and selects a recent suffix without cutting
between tool calls and their results. If the trailing tool batch alone exceeds the remaining input
budget, it returns a failed result with a nonempty `blocking_error` and no summary request. Callers
must not use the unchanged messages to continue in that case. Otherwise it can summarize prior
history and any split-turn prefix, track cumulative file operations, and preserve the original
messages and captured usages if a summary request fails.

Rust callers loading local references use `mf_compiler::load_workflow(path)?.definition` or
`resolve_flows(&definition, Some(directory))?.definition` before preparing the graph. Definitions with
only built-in references can also use the existing planning and compilation entry points directly.
`embed_workflows` packs the root and files explicitly listed with `EmbedRequest::with_source`, emitting
Cargo rebuild dependencies for those files without linking providers in the build script. Generated
modules resolve declared children with the host registry in `plan(&registry)`, `manifest(&registry)`,
and preparation. They never fall back to the filesystem for missing packed sources. See
[embedding workflows](embedding.md) for the two-stage API. For dynamic loading with host-owned Cargo
dependencies, use `load_embedded_workflow` followed by
`compile_resolved_definition`; provider declarations remain provenance and their paths need not exist.
`mf_chat::WorkflowProfile::from_path` provides this path-loading behavior for chat profiles.

An application can bind a frozen Flow to a host executor with
`NodeRegistry::register_flow(name, definition, prepared_subgraph)`. Calls using that name retain the
frozen definition for identity and observation, while preparation uses the registered input/output
contract and executor without constructing the child's node providers. A differing call definition or
duplicate registration fails explicitly. Use the same registry for compilation and instantiation;
these process-local bindings are not serialized into generated runners. Executors receive isolated
call arguments through `ExecutionContext::workflow_arguments` and implement their own transport and
startup binding. `mf run runner --chat` uses this mechanism to invoke a precompiled runner, including
its native stream coordinator, without rebuilding it or linking its custom nodes into the CLI.

## Passed subgraphs for custom nodes

Providers expose executable child values through receiver callbacks. `NodeConfig` selects top-level
`Flow` and `Option<Flow>` fields, including their `PreparedSubgraph` equivalents. It does not traverse
nested configuration structs or containers. Users do not add a separate declaration or change workflow
versions. A declared field accepts a local path, a built-in name, or an inline definition:

```json
{
  "version": "2026-10-28",
  "dependencies": {},
  "nodes": [{
    "id": "dispatch",
    "kind": "my-provider.dispatch",
    "config": {
      "body": {
        "definition": {
          "version": "2026-10-28",
          "dependencies": {},
          "nodes": [{"id": "value", "kind": "builtin.constant", "config": {"value": "hello"}}],
          "outputs": [{"name": "content", "node": "value", "port": "value"}]
        }
      }
    }
  }]
}
```

This fragment assumes a provider registering `my-provider.dispatch` with `NodeFactory::Subgraph`
and `Config::flow_parameters` extracting a `body: Flow` field; it is not a new core built-in. The
receiver also declares a `scope` (`Some(SubgraphScope::Loop)`, `Some(SubgraphScope::Iteration)`,
`Some(SubgraphScope::Host)`, or `None`), and the compiler derives Loop frames, item frames, and
host selectors from that declaration rather than from the kind string. Alternatively, use
`"body": {"path": "./worker.json"}` or `"body": {"builtin": "my-provider.worker"}`. Relative paths
belong to the source file that declares them. Providers decide their own input ports, selection,
child arguments, execution policy, result shape, and error handling. There is no global Flow environment.
Prepared children use the receiving field's canonical Serde name as their map key and static binding
identity. Ordinary JSON stays opaque. To pass a callable as a runtime argument rather than a node's
fixed configuration, use a Flow-valued edge as described below.

Source loading calls the selected receiver's `flow_parameters` callback, resolves only the returned
child values, and merges child dependencies for standalone compilation. Missing/null optional
fields produce no executable scopes; required fields still fail provider decoding. Planning freezes the selected
child tree as explicit `CompiledGraph.children`; preparation does not rediscover children from JSON.
Resolved child graphs are compiled into executable Flow objects and injected into those fields. JSON shape alone grants no executable
authority; ordinary fields containing `definition` or `path` remain ordinary data.
Missing required fields and malformed values fail configuration validation;
omitted optional Flow fields grant no handle. Every supplied body is validated before execution,
including unselected ones. Metadata inspection and child preparation never execute workflow work.

Generated runners construct prepared children from compiled plans without loading source files or
interpreting executable JSON at runtime. Runtime selector data cannot add children or discover unpassed
global registrations. Explicit host-executor bindings retain the existing frozen-definition checks and
cannot be emitted into standalone runners. Callable children with internal stream wiring use the
same frozen stream plans in interpreted and generated execution. In contrast, a native
`PreparedSubgraph::from_stream_factory` exposes all selections as emissions and has no terminal map.

Fixed child configuration does not itself add runtime-selected call targets or prescribe routers.
Flow-valued edges below add explicit callable transport without a standard argument/result envelope.
Call, Loop, Iteration, and custom nodes share one declared-child preparation and map-based factory contract. Every body uses the same complete Flow definition format under
ordinary configuration; no legacy Loop/Iteration body adapter is retained. Per-pass/per-item scope
and lifecycle semantics remain distinct. See
[node development](node-development.md#receive-and-execute-passed-subgraphs) for the public APIs.

### Pass callable Flow values over edges

A Flow can be an input or output value. Use the existing `builtin.parameters` node to declare and
receive a `"type": "flow"` parameter, just like other native workflow arguments. A caller supplies the
value through ordinary input edges or native `WorkflowArguments`; no named binding environment or
special parameter-default rule is involved.

When a definition needs a fixed Flow value, the existing `builtin.constant` accepts an explicit Flow
type. Its top-level `value` is prepared as a receiver-authorized source and its ordinary `value` output
publishes the callable without executing B. A flow constant also publishes `properties`: the callable's
own interface as plain JSON (`callable`, `startup`, `parameters`, `allowed`, `required`, `plain`,
`outputs`, `streams`, `stdin`), so a caller can consume it with ordinary value nodes:

```json
{
  "id": "policy",
  "kind": "builtin.constant",
  "config": {"type": "flow", "value": {"path": "./B.json"}}
}
```

A declares a normal parameter using the existing node:

```json
{
  "id": "params",
  "kind": "builtin.parameters",
  "config": {"parameters": {"policy": {"type": "flow", "secret": false}}}
}
```

Its caller supplies the value with the same `inputs` syntax used for numbers and strings:

```json
{
  "id": "callA",
  "kind": "workflow.call",
  "config": {"flow": "A"},
  "inputs": {
    "params.policy": {"$ref": "policy.value"}
  }
}
```

A can forward that parameter or call it with the existing `workflow.call`. In input-call mode, its
configuration declares the expected ordinary input/output ports and the callable arrives through the
`flow` input. Existing static `flow`/`body` configuration remains supported as a separate mode:

```json
{
  "id": "apply",
  "kind": "workflow.call",
  "config": {
    "inputs": [],
    "outputs": [{"name": "answer", "value_type": "string", "required": true}]
  },
  "inputs": {
    "flow": {"$ref": "params.policy"}
  }
}
```

The example expects a callable with no ordinary inputs and one required string output named `answer`.
Other ordinary arguments use additional input edges; there is no special argument/result envelope.
The invoker checks the received handle's exact input/output and stream-output contract before starting the body. Port
names are compared independently of declaration order. `flow` is reserved for the callable input.

For incremental outputs, add `config.stream_outputs`, using the same `PortSpec` array format as
`outputs`. It defaults to `[]`. For example, a callable with a terminal `answer` and incremental
`delta` declares both separately:

```json
{
  "inputs": [],
  "outputs": [{"name": "answer", "value_type": "string", "required": true}],
  "stream_outputs": [{"name": "delta", "value_type": "string", "required": true}]
}
```

Stream ports use ordinary edges. Dynamic Call forwards emissions with backpressure, validates their
types, and returns terminal outputs only after successful completion. Native prepared Event bodies
export emissions and have no terminal outputs; their existing invocation lifecycle handles draining,
cancellation, and joining. Native hosts can use `FlowValue::invoke_with_sink`; `invoke` drains and
discards emissions, matching `PreparedSubgraph::execute_in_context`.

Two calls to the same A can receive B and C independently, without modifying A or installing a named
binding environment. Existing identity and routing nodes can forward callable values without a JSON
round trip. Definitions remain frozen in `CompiledGraph.children` at their producer; passing a value
does not copy B into A's definition or reinterpret executable JSON at runtime.

`FlowValue` is a native callable capability, not workflow JSON, a filename, or a registry lookup key.
Code supplies the same value through typed node fields or native `WorkflowArguments`, using the same
argument transport as mf-chat's supplied-workflow composition:

```rust
let inputs = mf_runtime::WorkflowArguments(mf_runtime::Inputs::from([
    ("params.policy".into(), policy.into()), // policy: FlowValue
]));
let outputs = mf_runtime::FlowRuntime::default().execute_with_inputs(&a, inputs)?;
```

JSON input, environment variables, and JSON defaults cannot create a callable. Direct or nested business JSON
serialization fails explicitly; diagnostic snapshots render a safe opaque placeholder instead.

Constructing a Flow value validates its interface once; cloning and forwarding it do not revalidate
that contract. Internal prepared Flows execute through their existing engines, without an additional
Flow-value output validator or a second startup binding around the compiled executor. Dynamic Call
still checks that the selected handle matches its receiving signature, since that handle may vary
between invocations. Native callback implementations must honor their prepared port contracts.
At invocation, a body that depends on an implicit Loop/Iteration scope frame fails before execution.
Stdin requirements are checked after ordinary input binding; a conditional stdin declaration is usable
when its alternative input is supplied. An invocation that still requires stdin fails because dynamic
calls do not own a stdin resource. This does not prevent carrying the value through `parameters`.
Declared
ordinary input-call arguments are conservatively secret at the invocation boundary, so snapshots
cannot expose a selected callee's private input before its handle is decoded. Secret callable selection
also propagates to terminal and incremental values.
Invocation creates isolated input/value state while sharing the caller's cancellation and
worker limits. Native dynamic Call observation distinguishes the invocation node from the producer's
actual definition origin. Observed dynamic calls require a target origin in the running workflow's
frozen description; an unmapped native callback or a handle from a different artifact fails explicitly
rather than reporting fictitious child events. Native callbacks remain usable without graph observation.
Compiled Router invocations instead use the static candidate children described below; their execution
and observation follow the same child-scope protocol as a configured Call.
See the [complete three-file example](../examples/embedded-workflows) and
[embedding](embedding.md#repository-example).

### Construct native objects

`builtin.object` assembles named ordinary inputs without Serde or CEL. Declare the required input
types in `config.fields`; the `value` output is a map whose values retain their payload identity and
individual secret markers. Homogeneous fields expose `Map(type)`; heterogeneous and empty objects
expose `Map(Any)`, with checked edges validating narrower destination types.

```json
{
  "id": "tools",
  "kind": "builtin.object",
  "config": {"fields": {"calculator": "flow"}},
  "inputs": {"calculator": {"$ref": "calculator.value"}}
}
```

This is general native-value construction, not a tool registry or executable loader. The caller's
`calculator` key is a business name; it does not create a second callable identity.

### Host callback RPC

A finite `workflow.call` named `callback:<name>` declares an optional host implementation. Its
ordinary `body` defines the interface and runs unchanged when unbound. The compiled descriptor's
`callbacks` maps each unambiguous name to its exact static child path. Discovery follows
static calls and loop/iteration bodies, not tool values, routed copies, or callback implementations.
Multiple sites with the same name have no implicit winner. Embedders install `HostCallback` values
with `NodeRegistry::bind_callbacks`; no callback is a JSON startup argument.

Runners work standalone with either manifest version. Without any grant, `./flow` and
`mf run ./flow` use the local bodies and do not open a socket. Both disable stdin and
publish only selected business JSON on stdout (one object or ordered JSON Lines). Pass startup
parameters or use file sources; diagnostics use stderr. Telemetry uses its separate OTLP endpoint.

On Linux and macOS, a host granting callbacks or I/O creates a Unix stream listener in a private directory
and sets `MF_RUNNER_RPC_V1` for its immediate child to a JSON object such as
`{"parent":1234,"socket":"/tmp/mf-rpc-example/rpc","bindings":["lookup"]}`. `parent` is the
launcher's PID. All binding names must be unique and declared; isolated Tasks cannot receive callback bindings.
The runner connects as the client before provider construction. The host checks the kernel-reported
peer PID against its launched child and removes the listener after accepting that connection.
Nested executables do not inherit the grant. Normal CLI launches clear any ambient grant.

Callback-only launches retain the original LF-terminated UTF-8 request and response protocol.
For example, the runner writes `{"id":1,"binding":"lookup","args":{"values":{"query.key":"build_id"}}}`
and the host replies `{"id":1,"value":{"values":{"value":"b42"}}}`. Calls are serial, with one
shared sequence starting at 1 per connection. Both envelopes preserve sensitivity using optional
`private` paths inside `args` or `value` (lists of keys or decimal array indices); native handles
cannot cross the socket. Requests and replies are bounded to 2 MiB including LF. A broken granted connection,
malformed message, wrong ID, or failed handler fails the invocation without fallback or replay.
A host delivery receipt means the complete response was written, not that the workflow committed.

### Optional hosted I/O

A host may independently grant `io.inputs`, `io.output`, or `io.diagnostics` on that same connection,
with or without callbacks. Omitted flags are false. Values and handler implementations never go in
`MF_RUNNER_RPC_V1`. Rebuild a callback-only runner before granting I/O: older implementations reject
unknown grant fields rather than switching transports. File sources, provider environment bindings,
OTLP, and process exit status are unchanged.

A bare executable or ordinary `mf run` / `mf run --tui` does not need a host session. Native
hosts can opt into any combination of these capabilities through `mf-runtime`. Executable `--chat`
always uses hosted I/O, whether or not the executable declares a steering callback.

| Capability | Not granted | Granted |
| --- | --- | --- |
| Startup inputs | Named arguments, `--inputs`, or `--inputs-file` | The runner pulls `{"get_inputs":{}}` once, before provider construction; the host replies `{"inputs":{"values":{"params.model":"example"}}}`. No argument file is needed. |
| Business outputs | One JSON object or live JSON Lines on stdout | One `{"output":{...}}` per selected record, including a finite result. No copy on stdout. |
| Runner diagnostics | stderr | `{"diagnostic":{"level":"warning","message":"..."}}` or level `error`. Raw plugin output, panics, early or interrupted launches, and transport failures can still write stderr. |
| Invocation callback | Authored local body | A declared finite Call requests its bound handler and waits for the matching response. |

When a compiled graph or one of its children declares portals, its manifest version is `2026-12-02`.
For that version the host can include a separate `portals` map in the startup reply, for example
`{"inputs":{"values":{}},"portals":{"values":{"compaction":{"enabled":false}}}}`.
It uses the same sensitivity encoding as `inputs` and shares the same frame envelope. The runner installs
it on the execution context; these keys are not workflow arguments or CLI flags. The host omits
`portals` for `2026-11-28` runners and when the map is empty.

An input grant is exclusive with every CLI business-input transport, even an empty `--inputs={}`.
The same schema, environment/default resolution and stdin rejection apply. The 1 MiB argument budget
does not: hosted startup values are already in host memory on an authenticated connection, so only the
32 MiB business frame envelope bounds them. Startup and callback arguments support the same `private`
paths. Business output values have the same JSON representation as stdout, not native privacy labels.
For example, a chat consumer sees
`{"output":{"answer":{"text":"Hi","model_call_id":"m1"}}}` and later an `output` carrying `append`.
Neither is a callback, a model-context commit, or an OTLP record.

Consumers run in wire order. A slow consumer backpressures the writer; events do not consume callback
IDs or require per-record responses. Control frames are limited to 2 MiB and business frames — including
the startup reply — to 32 MiB, including LF. With output or diagnostics granted, the runner ends the
exchange with `{"flush":{}}`;
the host replies `{"flushed":true}` only after all prior events have been accepted. This one drain
receipt prevents child exit racing a delayed or failed sink. EOF alone is not a receipt. The host
still checks process status and its application contract. Failed deliveries never retry or fall back
to another transport. See [embedding](embedding.md) for the host API.

### Supply an already-built runner

Unix hosts can load an existing Linux ELF64 or macOS Mach-O64 runner as the same
native capability using `mf_tui::runner_flow::load`. A's parameter declaration and
`workflow.call` edges stay the same:

```rust
let policy = mf_tui::runner_flow::load(
    std::path::Path::new("./policy-runner"),
    vec![mf_runtime::PortSpec::new("answer", mf_runtime::ValueType::String, true)],
)?;
let inputs = mf_runtime::WorkflowArguments(mf_runtime::Inputs::from([
    ("params.policy".into(), policy.into()),
]));
let outputs = mf_runtime::FlowRuntime::default().execute_with_inputs(&a, inputs)?;
```

The loader prepares a reusable `mf_tui::runner::PreparedRunner` without launching or recompiling it.
Loading reads and validates the embedded manifest, caches the observation description and terminal
versus record output mode, and checks the host's output contract. `FlowValue::external` derives its
input schema and output contract from that manifest; internal nodes and definition identity stay with
the independently observed runner, not the caller-side prepared body.
Existing manifests describe input types but only output names and optionality, so the
host supplies output types explicitly. Names and requiredness must match the manifest;
returned values are type-checked on every call. The executable must remain available,
but its source, providers, and build tools are unnecessary at invocation time.

Each call uses fresh private arguments and a fresh supervised process. Cancellation
terminates the process group; exit, capture, and JSON decoding failures retain their
typed causes. Terminal-JSON runners expose terminal outputs. JSON-record runners expose every selected
output as a stream port, including selections produced at startup or completion. They return no
terminal map. This wire mode includes finite streaming workflows as well as autonomous Event workflows.
Since records can come from different execution domains, the derived stream ports are optional per
record (`required: false`); the loader's supplied ports still match the manifest's selection optionality.
Use `policy.stream_output_ports()` to inspect that derived contract. Records are forwarded live through
the shared process supervisor, without accumulating the stream into a terminal result.
Arguments and results cross a JSON boundary, so nested callable arguments cannot cross
into the subprocess. Output values are conservatively secret because runner JSON does
not preserve native privacy labels. The subprocess uses its own internal
workers rather than sharing in-process scheduling state.

The caller observes the invoking node's input, output, and completion. The runner has
its own description, run identity, and telemetry; `load_with_observer` exposes a live
`LocalObservation` for each invocation. No child definition is added to A. Graph
telemetry remains enabled; subprocess value snapshots are disabled because existing
runner input transport cannot preserve the caller's privacy labels. Native hosts
implementing other independently observed executors can use `FlowValue::external`
with a validated manifest and a sink-aware executor using the same boundary semantics.

`--chat` and runner-backed Flow parameters share `mf_tui::runner::RunnerInvocation`
for launch, live observation, cancellation, output draining, and process-group cleanup.
Runner-backed Flow parameters use an argument file and read JSON from stdout. Executable chat
requires [hosted I/O](#optional-hosted-io), including for finite replies. Its conversation decoder
retains only a validated terminal reply for recovery, never preview fragments, and reconciles it with
observed usage events. Its streaming composition uses `PreparedSubgraph` and `workflow.call`; runner-backed Flow
values select terminal or record transport from the manifest and use the same executor.

Both `--chat` and runner-backed Flow values hold the same prepared-runner abstraction.
Invocations use its cached description and output mode without rereading, comparing, or revalidating
the manifest. They resolve this call's arguments and environment bindings, evaluate conditional stdin
requirements, and supervise process launch, cancellation, draining, and cleanup. Actual external
outputs are still validated on every call. The host must keep the executable unchanged while reusing
a prepared runner; after replacing it, load a new prepared runner. Missing or invalid artifacts fail
during loading, while a subsequently missing or unlaunchable executable fails at process startup.

## Configured Flow tools

A Flow owns its own callable properties. `builtin.constant` with `type: "flow"` publishes both the
native capability (`value`) and its interface as plain JSON (`properties`), derived from the prepared
body: `callable`, `startup`, `parameters`, `allowed`, `required`, `plain`, `outputs`, `streams` and
`stdin`. Nothing is inferred from the source JSON, re-declared in a tool record, or exposed as a
separate projection node. `callable` requires exactly one startup node and no stdin. A Flow may have
incremental outputs alongside its terminal interface, but a stream-only result is not callable.
A callable body publishes `allowed` (unconfigured, non-secret input names
mapped to JSON Schema) and `required` (effective required names, already excluding configured inputs
and inputs with an environment or default). `plain` reports the sole required string `content` output that encodes as plain text.

`mf-chat.agent` accepts a fixed `params.tools: Map(Flow)` plus `params.tool_properties: Map(Object)`
holding, per business name, the caller-owned `description`, optional `parameters` documentation, and
the constant's `interface`. Supplying more tools changes only those collections, not the Agent
definition, Loop variables, catalog nodes, or dispatch ports. The Rust `agent_definition()`,
`tool_catalog_definition()` and `tool_uses_definition()` APIs return those same fixed definitions; none
accepts a tool list or generates per-tool graph IDs.

One `builtin.constant` per tool supplies both the Flow and its properties. A `builtin.object` builds the
native `Map(Flow)`. The matching properties map is JSON and can be assembled with `builtin.object` or
CEL. A fixed catalog Iteration visits the properties map, using each business key as the tool name, and
projects a model definition with a CEL `builtin.code` node. Three assertions validate the whole
catalog before any model request, including when no tools are called: each tool has exactly one startup
node with a terminal interface and no stdin, its only permitted stream is a string named `progress`,
only declared inputs are documented, and no public input
is runtime-only. Dispatch consumes original calls and the same properties map. It tags each `progress`
update with the model call ID, tool call ID, and tool name before forwarding it as `tool_output`.

`mf-chat.tool-uses` is an ordinary composed Flow. Per call it classifies the request and validates
the arguments against the tool's projected JSON Schema with CEL (`json.validate`, including any
JSON Schema constraints declared on `builtin.parameters` or merged from `tool_properties.<name>.parameters`),
then activates an explicitly authored `builtin.router` only when validation succeeds.
The router owns the caller's statically bound tool branches and selects one enabled child at runtime,
reusing Call's invocation implementation rather than generating Call nodes. An `exclusive` input joins the selected result for
`llm.tool_result`. Unknown tools, non-object or syntactically invalid JSON arguments surfaced by
`builtin.llm`, unknown or secret argument names, missing required arguments, and JSON Schema
violations become tool-result content without invoking the tool body. Argument names travel flat and are qualified to
`node.port` when they identify a single startup port; an ambiguous flat name is rejected. Child input
validation failures are caller-data failures and become business results, while blank call IDs,
cancellation and infrastructure failures still fail execution.

Assertions cover tool structure; types and requiredness come from the prepared interface. Configure
Flow startup inputs directly on the producing `builtin.constant` with `config.inputs`. Values use the
same execution-time `$ref` and `$template` expressions as node configuration:

```json
{
  "id": "calculator",
  "kind": "builtin.constant",
  "config": {
    "type": "flow",
    "value": {"path": "agent-calculator/calculator.json"},
    "inputs": {
      "left": {"$ref": "params.fixed_left"}
    }
  }
}
```

Declare `params.fixed_left` in the caller and add an explicit dependency from `params` to `calculator`;
templates do not establish execution order.
Names may be flat when unambiguous or qualified as `node.port`. Preparation validates names, aliases,
template syntax, and literal types without reading context or environment. Each producer execution
resolves templates against its own context and publishes an immutable Flow containing only the
configured native values, not the context itself. Subsequent calls use fresh invocation state.

Configured inputs are removed from `allowed` and `required`, even when public; `parameters` marks them
with `configured: true` without disclosing values. Only remaining public inputs enter the model schema.
The example above exposes only `operation` and `right`; omitting the `left` binding leaves it
model-visible again. Parameter `default` and `env` declarations remain fallback sources, not immutable
configuration. Tool documentation may describe configured public inputs, but their
fields are omitted from the model schema. Unconfigured runtime-only public inputs remain invalid.

Neither models nor ordinary callers can override configured inputs, including through qualified aliases.
Normal Flow calls and frozen Router branches merge the same configured values before ordinary input
validation. Secret markers stay on their values and do not taint unrelated calls. There is no separate
Agent argument map or merge node. Configured values stay out of the model catalog and model-generated
call records; model-visible tool results retain their normal business content. Literal credentials
remain embedded in artifacts, so use context references to secret startup parameters for real keys.
Because a dynamic caller cannot enumerate unexpected keys, an unknown-argument report is coarser than
a compiled adapter's single-key message; a missing required argument is still named.

Tool constants remain the caller-owned static declarations. The compiler follows their provenance
across ordinary data edges and Call boundaries, then binds each executable definition directly beneath
its authored router. Different call sites may bind the same callee source with different route sets.
Runtime map entries carry the configured values for their selected capability but cannot replace a
compiled body. The router invokes its selected child through Call's shared implementation. Resolve external tool
sources in their original directory before composing when that directory differs from the composed
workflow's directory. There is no runtime JSON catalog override or lexical `flow_ref` transport. Tool
dispatch remains terminal-only; native dynamic Calls and existing observed-item nested-scope limits are
unchanged.

`mf-chat.agent` calls `mf-chat.tool-catalog` once, then seeds the `loop.run` working messages from
`params.messages`. Each pass sends that working list to the model. After a complete tool batch,
the Agent reads `%portal.compaction` in a local callable Flow and supplies `params.compaction` to
`mf-chat.chat-compact` before pulling steering. A blocking budget error ends the pass with failed
status and the complete tool exchange in `append`.
Otherwise, a summary replaces only the working messages; the loop records the original additions
separately. A completed answer precedes any steering received at that boundary.
Without a host-supplied policy, the Agent skips between-round compaction. The loop continues while the
model requests tools or a [steering message](chat.md#queuing-and-steering) arrives at a complete
reply boundary, without a fixed round limit. `callback:steering` is a finite, zero-argument
host-bindable Call, not a transport endpoint or model tool. After a completed reply or a completed
tool batch, the Agent calls it with no arguments to pull any pending `messages: List(Object)`. It
skips steering on failed outcomes. The steering callback never receives or rewrites the transcript.
A completed text answer continues only if steering returns messages. Without a host binding, the
default returns an empty list. The [round body](../crates/mf-chat/workflows/agent.json) appends
steering messages after the completed exchange. The Agent invokes `mf-chat.agent-turn` for each request
and `mf-chat.tool-uses` for tool-call batches. The latter uses native parallel Iteration for ordered
tool results. Generated assistant call batches precede their tool results, and the terminal assistant
is included in the exported `messages` additions. Request history is not echoed. Append-only
chatflows can use working summaries between tool rounds. Forward the Agent's optional `append` and
`replace_context` outputs only if that checkpoint should survive the invocation. See [chat compaction](chat.md#automatic-and-reusable-compaction-mf-chatchat-compact).

Completion also returns `status`, final `text`, `usages`, and `error`, while `answer` streams assistant
text, including tool-call preambles. Captured provider failures retain completed rounds and their
usages with failed status; an unresolved batch is permitted only at the end of a failed prefix.
Cancellation still applies.
The same Agent handles empty, single-tool, and multi-tool collections. For no tools, supply empty
`tools` and `tool_properties` objects with `builtin.object` and `fields: {}`; there is no separate
empty-Agent definition.

`mf-chat.agent` also accepts optional `params.dynamic_tools: List(Object)` (default `[]`) and
`params.dynamic_tool_routes: Map(Object)` (default `{}`) for runtime-discovered external tools such as
[MCP Streamable HTTP tools](#mcp-streamable-http-client). Each dynamic tool entry supplies `name`,
`description`, and an object `input_schema`; its matching route entry supplies `dispatcher` (a static
Flow key in `params.tools`), `tool_name` (the remote tool name), and `input_schema`. Before the first
model request, the Agent asserts that dynamic tool names are unique, match `dynamic_tool_routes`, and
do not collide with `tool_properties`. During dispatch, `mf-chat.tool-uses` validates arguments against
each route's `input_schema` with CEL `json.validate` and routes valid calls through `builtin.router`
to the compiled `dispatcher` Flow with `{"name": tool_name, "arguments": call.arguments}`, preserving
`progress` stream forwarding without breaking static Flow provenance.

### Structured Agent with Terminal Tool Calls (`mf-chat.terminal-agent`)

When a workflow needs a validated JSON payload from a model—especially weaker models that struggle to
emit clean raw JSON in plain assistant text—use the built-in `mf-chat.terminal-agent` Flow (backed by
`mf-chat.terminal-tool-catalog` and `mf-chat.terminal-tool-dispatch`). It shares `mf-chat.agent-turn`,
`mf-chat.tool-uses`, `%portal.user_agent`, `%portal.compaction`, and `callback:steering` with
`mf-chat.agent`, while requiring the model to finish by calling one of the caller-declared terminal
tools in `params.terminal_tools: Map(Object)`.

Each entry in `params.terminal_tools` (one or more named tools per agent) uses either mode:

- **Schema mode:** declare `description` and an object `input_schema` (`type: "object"`). The tool name
  must not appear in `params.tool_properties`. When called alone, `json.validate` in CEL validates
  `call.arguments` and, on success, terminates the loop with `terminal_tool = <name>` and
  `payload = call.arguments`.
- **Flow mode:** declare `description`, `interface` (from a `builtin.constant` Flow's `properties`, which
  natively includes `input_schema` and any parameter `description`/`schema` declared on
  `builtin.parameters`), and optional `parameters` documentation/constraints, and supply the matching Flow
  value in `params.tools` (omitting it from ordinary `params.tool_properties`). When called alone,
  arguments are validated against the projected JSON Schema first and then dispatched through
  `builtin.router` (which also enforces `builtin.parameters` JSON Schema constraints natively). If the
  router returns `{"error": ...}` or the Flow outputs a non-empty string `error` field, the error is fed
  back to the model for self-correction; otherwise the loop terminates with `terminal_tool = <name>` and
  `payload = outputs`.

Ordinary tools in `params.tools` / `params.tool_properties` can coexist with terminal tools and still
run through `mf-chat.tool-uses` with default JSON Schema validation. `builtin.llm` surfaces syntactically
invalid JSON tool call arguments as non-object strings so the outer agent loop can feed the error back
and remain observable in both Chat TUI and Graph TUI. `params.max_iterations` defaults to `0`
(unlimited, matching `mf-chat.agent`), while `params.max_retries` (default `3`) bounds **consecutive**
error/non-progress turns to prevent infinite loops—resetting to `0` whenever an ordinary-only tool turn
produces at least one successful tool result:

- Plain-text replies without a tool call append a corrective `user` reminder (customizable via
  `params.reminder_prompt`) and increment consecutive retries.
- Invalid terminal tool arguments, Flow rejections, or ordinary-only turns where every call errors
  return `{"error": ...}` tool results and increment consecutive retries so the model can self-correct.
- Mixing ordinary tools with a terminal tool, or calling multiple terminal tools in one turn, executes
  any ordinary calls, returns explicit error tool results for the premature/duplicate terminal calls
  so every `tool_call_id` remains balanced in the transcript, and increments consecutive retries.

On success, `mf-chat.terminal-agent` publishes `status: "succeeded"` together with optional
`terminal_tool`, `payload`, and `tool_call`, alongside the standard `text` (JSON-encoded `payload`),
`messages` (closed with an `assistant` message carrying the JSON payload and `terminal_tool` /
`payload` metadata so `--tui --chat` and `--web --chat` validate and render the turn natively),
`usages`, `error`, `append`, `replace_context`, and streaming `answer` / `tool_call_delta` /
`tool_output` ports. On failure or budget exhaustion, `terminal_tool`, `payload`, and `tool_call`
are omitted. See [the structured terminal-agent example](../examples/terminal-agent-structured.json),
which exposes both the structured outputs and the chat `append` / preview contract for
`mf run --tui --chat`.

In the TUI, `--tui`, chat Inspect, and the chat Flow execution panel share the same default summary
view: bodies with statically bound Router routes start at `[~]` showing only their bound tool
subgraphs, and bodies without static routes start folded (`[+]`). On `builtin.router` itself, `c` toggles
between showing the actual route subgraphs inline (`[~]`, the default) and hiding them all (`[+]`).
When the Agent body is expanded,
its [node clusters](#node-clusters) still fold preparation, reply handling, and state updates by
default while keeping the model turn and tool dispatch visible. Press `l` to expand a body, or `c`
to cycle a body's view or toggle a cluster. These folds do not change execution order, streams, or
outputs.

The [calculator chat Flow](../examples/chat-calculator-flow.json) loads
[the calculator](../examples/agent-calculator/calculator.json) as a Flow constant. The `tools` object
holds the native Flow, and one CEL node assembles `tool_properties` from its `properties` output and a
fixed description. The Agent derives argument names, types, and requiredness from the interface;
the example needs no separate parameter documentation map or CLI settings for tool text. The
calculator supports add, subtract, multiply, and divide and returns a plain-text numeric result. The
chat Flow exports status, generated messages, usages, and error in `append`. Compile and run it with
`--chat`:

```sh
nix develop --command cargo run -p mf-cli --features development-support -- compile examples/chat-calculator-flow.json --output target/chat-calculator
nix develop --command cargo run -p mf-cli --features development-support -- run target/chat-calculator --chat --params.model your-model
```

The [DeepSeek web Agent](../examples/chat-deepseek-flow.json) follows the same pattern with
[Search](../examples/agent-deepseek/search.json) and [Fetch](../examples/agent-deepseek/fetch.json).
Both Flow constants bind the DeepSeek endpoint and credential, keeping those inputs out of the model
schema.

Independent searches can run in parallel; subsequent rounds can fetch a discovered URL before
answering. Search returns structured results, and Fetch returns the page title and Markdown. The
model sees only `query` and optional `count` for Search, or `url` for Fetch.

The example exposes distinct settings for each provider:

| Root parameter | Purpose | Environment fallback / default |
| --- | --- | --- |
| `params.llm_model` | Chat model | `your-model` |
| `params.llm_base_url` | Chat Completions prefix | `https://api.openai.com/v1` |
| `params.llm_api_key` | Chat model credential | `OPENAI_API_KEY` |
| `params.deepseek_base_url` | Search/Fetch prefix | `DEEPSEEK_BASE_URL` / `https://api.deepseek.com` |
| `params.deepseek_api_key` | Search/Fetch credential | `DEEPSEEK_API_KEY` |

Explicit arguments override environment fallbacks. The model and tool credentials are never implicitly
shared, even when both services are provided by DeepSeek. Export the two keys in your shell, then run:

```sh
nix develop --command cargo run -p mf-cli --features development-support -- compile examples/chat-deepseek-flow.json --output target/chat-deepseek
nix develop --command cargo run -p mf-cli --features development-support -- run target/chat-deepseek --chat --params.llm_model your-model --params.llm_base_url https://api.openai.com/v1 --params.deepseek_base_url https://api.deepseek.com
```

`params.llm_api_key` and `params.deepseek_api_key` can also be supplied explicitly, although environment
fallbacks avoid putting credentials in shell history and process arguments. Tool wrappers receive
configured values and do not independently read credential or endpoint variables. Compilation requires
neither credential and makes no provider requests.

For PiP observation, request two independent searches followed by fetching their useful sources.
The running tool path ends at `builtin.deepseek.search` or `builtin.deepseek.fetch` beneath the
Agent Loop, dispatch Call, parallel Iteration, and Router. Actual network latency determines how
long each node remains visible; this example does not insert artificial delays or force tool use.
Search and Fetch requests may incur provider charges. Their failures and cancellation retain the
existing tool-dispatch behavior; the example does not add hidden retries.

The [context-replacement example](../examples/chat-context-flow.json) calls the same calculator Flow,
then selects either its unchanged `append` result or a separate `replace_context` branch. With
`params.compact = true`, an explicit summary-model call reports its own `compaction` usage and returns
summary-only continuation plus all original display additions, including this turn's tool results.
Both root selections are optional; one produced result is required, without a convergence node or
new Flow syntax. A failed/incomplete summary is a failed audit result, not an implicit fallback or retry.
See [the chat protocol](chat.md#shared-conversation-contract) for publication and independent-view rules.

Run the concrete addition/unknown-tool example, or emit its definition for standalone compilation:

```sh
nix develop --command cargo run -p mf-chat --example flow_tools
nix develop --command cargo run -p mf-chat --example flow_tools -- target/flow-tools.json
nix develop --command cargo run -p mf-cli --features development-support -- compile target/flow-tools.json --output target/flow-tools-runner --build-dir target/flow-tools-build
nix develop --command ./target/flow-tools-runner --params.calls='[{"id":"one","name":"add","arguments":{"left":2,"right":3}}]'
```

`builtin.router` is a composite selection-and-call node. Configuration `{"routes":["first","second"]}`
fixes its full static branch set. The `route` input selects **one** eligible child, and `arguments`
provides its flat input object. `enables` is an allowed subset, not a list of branches to execute.
Omission enables all routes; `"enables": []` disables all. Unknown or disabled selections return an
error result without invoking any child. Blank, reserved `else`, and duplicate routes are rejected,
as are duplicate or unknown names in `enables`. The terminal output is always the same `result: Object`,
independent of the number of branches.

`workflow.assign` with `{"variable":"%choose.enables"}` replaces the router's enabled array. The
runtime checks that it is a duplicate-free subset of the static routes before committing the write.
Assigning `routes`, `config`, or an unknown field is rejected. Use an explicit `write.done` prerequisite
on the router; referencing another node does not order it after a writer. State belongs to the current
invocation and is isolated across Calls and item/container frames. Writes never add ports, change
compiled children, or exclude disabled branches from static validation. This target requires no
additional node kind or synthetic graph node.

The router's optional `flows: Map(Flow)` input supplies static provenance. The compiler follows that
map through Call parameters and shared Loop/Iteration inputs, binding one child per route in
`CompiledGraph.children[router_id]`. An authored empty `routes` list is filled from the discovered
superset; an explicit nonempty list must match it. Branch bodies live in the child tree, not in
synthetic config fields. The router remains the authored node: there is no dispatch template,
per-route Call-node expansion, or generated result-join topology.

ToolUses does not rewrite `%execute.enables`: its `params.tools` map is fixed, so the compiler-bound
route set is already the exact enabled set. Generic callers that need runtime narrowing can still use
`workflow.assign` on `%<router>.enables`; that state is optional rather than required boilerplate.
The runtime never selects an executor from the supplied handles, so substituting a handle cannot
replace a static target. An empty map binds no children. No caller-specific Agent source or ordinal
candidate IDs are needed.

Providers declare capability provenance with `NodeFactory::WithFlowBindings`, wrapping their existing
factory. `FlowBindingSource` describes child exports, forwarded inputs, and native object fields;
`FlowBindings::invocation` names a receiving node's Flow-map input. These callbacks inspect metadata
only and never run node work. `NodeFactory::BoundSubgraph` declares the expected static child names
without treating ordinary config as Flow definitions. Opaque transformations conservatively retain
incoming capabilities. Discovery is independent of inferred port types; sources without declared
provenance cannot introduce static bodies. All discovered bodies are checked, whether enabled or not.
The final artifact retains the authored router and its children, so replay, generated runners,
descriptions, and TUI need no rediscovery or runtime graph projection.

Router invocation reuses Call's argument qualification, isolated call context, cancellation checks,
and typed errors. It returns a `result` envelope containing `outputs` or a recoverable business `error`.
Arguments are conservatively private in snapshots, and business-error envelopes are private.
Cancellation, observation/contract, resource, and output failures propagate rather than becoming
business results. Recovery is fail-closed: explicit ordinary node execution failures, including known
Call wrappers, are recoverable. Providers may also return a typed
`NodeExecutionError::BusinessFailed` retaining their own domain-error source. Unknown plugin errors
are not assumed to be business failures.

By default the Router exposes no stream ports. Set `config.forward_stream` to the name of a public
child stream to forward each matching value on the optional `update` port as `{context, value}`.
`stream_context` is an optional object input (default `{}`), not a child argument. Other emissions
are ignored. A route without a matching stream still returns its normal terminal envelope. A private
route selection keeps its updates private, just like the terminal result.

## Node clusters

Version `2026-10-23` accepts an optional `clusters` array in the root graph and in Loop and Iteration bodies. Clusters
group existing nodes for inspection only; they do not add scheduling dependencies, input bindings, or executable
nodes. The [clustered example](../examples/clustered-workflow.json) compiles to the same result as
[the scalar example](../examples/cel-scalar.json).

```json
{
  "clusters": [
    {
      "label": "Load and validate",
      "annotation": "Read the input and enforce its schema invariants.",
      "collapsed": true,
      "nodes": ["read", "parse", "validate"]
    }
  ]
}
```

`label` is the short single-line title shown in the graph. `annotation` is the longer explanation shown inside the
cluster and in Details. Cluster geometry reserves the title's full terminal-cell width in both expanded and collapsed
views. Annotations wrap above the leftmost expanded member or below the collapsed node's summary, with space reserved so
connections cannot overwrite the text. Expanded cluster boundaries also reserve their frame cells: connections leave and
enter through member ports and cross a frame only perpendicularly, with pass-through crossings drawn as `┼` junctions.
Both views preserve line breaks and indentation. Details wraps annotations to the pane width and scrolls by the visible
page height.
Both are required and bounded. Members belong to the containing scope, must be unique, and a node can belong to at most
one cluster. Clusters are flat and cannot contain `%loop` or `%iteration` synthetic sources. A cluster may contain a
Loop or Iteration node as an opaque member.

Version `2026-11-11` adds the optional Boolean `collapsed` field, defaulting to `false`. When true, the TUI initially
shows the aggregate node instead of every member; this is useful for groups of initial constants and other supporting
plumbing. The field is observation metadata and does not change scheduling or workflow results.

In the terminal UI, `c` collapses or expands the cluster containing the selected node, regardless of its initial value.
A collapsed cluster is drawn as one node with the short label and an aggregate status; connections to its members attach
to that node and internal connections are hidden. Expanding restores the member nodes while keeping the annotation
visible. Later folding changes are local to the TUI session and never modify the definition. Older TUI readers reject
the new description version before execution.

## Node dependencies

The required `dependencies` object maps aliases to node packages. Aliases identify packages; workflow `kind` values are the names registered by those packages. A package can register several kinds. All declared packages participate in the build, and built-ins must be declared explicitly.

```json
{
  "dependencies": {
    "http": {
      "package": "example-http-nodes",
      "version": "1.2",
      "features": ["json"],
      "default-features": false
    },
    "local": {
      "package": "local-nodes",
      "path": "./nodes/local"
    }
  }
}
```

Each entry requires `package` and exactly one source: a crates.io `version`, a `git` URL with a full commit `rev`, or a local `path`. Features default to empty and default features are enabled. Unknown fields and incomplete or conflicting sources are rejected. The package names above are illustrative.

Built-in nodes and subgraph declarations are provided by node packages. Include `mfn-core` for the
Loop declaration; its assignment and exit controls are supplied by the engine. For example,
[the CEL scalar Flow](../examples/cel-scalar.json) declares both packages it uses (these paths are
relative to the definition in `examples/`):

```json
{
  "dependencies": {
    "core": { "package": "mfn-core", "path": "../crates/builtin-nodes/core" },
    "code": { "package": "mfn-code", "path": "../crates/builtin-nodes/code" }
  }
}
```

`mfn-core` provides the constant feeding the expression; `mfn-code` registers `builtin.code`. A Flow using only `builtin.code` needs only `mfn-code`. Replace local paths with available registry versions or pinned Git sources when compiling outside this checkout.

Paths resolve relative to the canonical definition's directory, including when the definition is accessed through a symlink. `order.json` uses `order.lock`; `order.flow.json` uses `order.flow.lock`. An extensionless definition has `.lock` appended. Different Flows can use independent dependencies in one directory. Compilation never rewrites the definition.

CLI provider discovery and final source resolution are separate phases. Temporary provider probes may repeat
metadata discovery until the selected dependency closure stabilizes. Their partial handoff is a `FlowDiscovery`,
not a `ResolvedWorkflow`. The stable provider-linked process then fully resolves the original sources once,
using its selected registrations rather than the CLI host's registry. The CLI calls `plan_resolved_workflow`
with that result to freeze the standalone plan. Source and provider paths retain their declaring-file semantics,
including sources outside the root's directory. The runner does not perform startup source resolution.
Existing `--locked` validation, authoritative-lock handling, and discovery retries remain unchanged.

## Migrate older definitions

Definitions with version `2026-09-24` are rejected with a migration diagnostic. Change the version to `2026-09-26` and add `dependencies` declaring the packages that provide every node kind, including built-ins. Definitions that require no plugin declarations may omit `dependencies` or use an empty object. Node configuration, connections, and selected outputs retain their meanings.

Built-in body sources use the `%` prefix: `%loop` for Loop variables and `%iteration` for Iteration
items. In earlier definitions, replace `$loop` with `%loop` and `@iteration` with `%iteration` in
edge endpoints, body result selections, and context output references before recompiling. For
example, `$loop.count` becomes `%loop.count`, and `@iteration.items` becomes `%iteration.item`.

## Built-in nodes

Declare the package for each built-in kind you use. `mfn-core` provides the basic nodes; `mfn-code` provides the optional CEL Code node. To migrate older definitions, replace `mfn-constant` and `mfn-identity` dependencies with `mfn-core`, retaining node kinds and edges, then rebuild without `--locked` to update the adjacent lock. Subsequent builds can use `--locked` again.

| Package | Kind | Configuration | Input ports | Output ports |
| --- | --- | --- | --- | --- |
| `mfn-core` | `builtin.constant` | Required `value`: any JSON value, or `type: "flow"` with a prepared Flow source | None | `value`: inferred from the configured value; a flow constant also publishes required `properties`: its interface as an `Object` |
| `mfn-core` | [`builtin.parameters`](#parameters) | Named parameters with types, optional `env` and `default`, and `secret` (default `true`) | One typed input per parameter; exposed at startup when initial | One matching typed output per parameter |
| `mfn-core` | `builtin.identity` | None | Required `input`: any value | `value`: the unchanged input, with its known type |
| `mfn-core` | `builtin.object` | Required `fields`: field names mapped to value types; may be empty | One required input per field | `value`: native map preserving field payloads and secrets |
| `mfn-core` | `builtin.if_else` | Nonempty ordered `branches` | None; activated by execution prerequisites | One boolean activation output per branch, plus `else` |
| `mfn-core` | [`builtin.assert`](#assertions) | Required structured `condition` and static failure `message` | None; reads explicit upstream outputs from context | None; false fails execution |
| `mfn-core` | `builtin.iteration` | Body graph, mode, and item error policy | Required `items`: array or object | `results`: collected array |
| `mfn-core` | [`builtin.batch`](#batch-collection) | Positive `max_items` and `max_wait_ms`; streaming mode | Required `item`: `T` | `items`: whole ordered `List(T)` batches |
| `mfn-core` | [`loop.run`](#structured-loop) | `variables`, full Flow `body`, and at least one of `until` or `max_iterations` | One initial-value input per variable (required without `initial`) | One required final-value output per variable |
| `mfn-code` | `builtin.code` | Required `language`, `inputs`, and `code` | Required ports named and typed by `inputs` | Required ports named by `code`, with inferred types |
| `mfn-deepseek` | [`builtin.deepseek.search`](#deepseek-web-search-and-fetch) | Endpoint, credential reference, and deadline | Required `query`; optional search controls | `results`: complete structured search results |
| `mfn-deepseek` | [`builtin.deepseek.fetch`](#deepseek-web-search-and-fetch) | Endpoint, credential reference, and deadline | Required `url` | `title` and Markdown `content` |
| `mfn-llm` | [`builtin.llm`](#llm-configuration-and-conversation-values) | Model, endpoint, credential reference, generation parameters, deadline, and reply limit | Required `messages`; optional `tools` and `tool_results` | Current assistant `message`; required `text`, `outcome`, and `tool_calls`; optional `usage` and `finish_reason` |
| `mfn-llm` | [`llm.model_info`](#read-only-model-discovery-and-metadata-lookup) | Model, endpoint, credential reference, deadline, and `capture_errors` | None | Required `status`, `model`, and `info`; optional `context_window`, `max_output_tokens`, and `error` |
| `mfn-llm` | [`llm.list_models`](#read-only-model-discovery-and-metadata-lookup) | Endpoint, credential reference, deadline, and `capture_errors` | None | Required `status` and `models`; optional `error` |
| `mfn-mcp` | [`builtin.mcp.list_tools`](#mcp-streamable-http-client) | Streamable HTTP `endpoint`, credential reference, optional custom `headers`, and `timeout_ms` | Optional `allowed_tools`, `denied_tools`, `name_prefix`, and `dispatcher` | `tools`, `definitions`, `name_map`, and optional `routes` |
| `mfn-mcp` | [`builtin.mcp.call_tool`](#mcp-streamable-http-client) | Streamable HTTP `endpoint`, credential reference, optional custom `headers`, `timeout_ms`, and `capture_errors` | Required `name`; optional `arguments` and `timeout_ms` | `status`, `is_error`, `content`, `blocks`, optional `structured_content`, and optional `progress` stream |

The built-in Loop is registered as `loop.run`. Its settings belong in the node's ordinary `config`
object, including the complete Flow definition in `config.body`. See [Structured Loop](#structured-loop) for its body and control kinds.

`mfn-core` registers `builtin.iteration` for explicit dependency selection. The compiler and runtime orchestrate its
body because an ordinary node invocation does not schedule a subgraph. Body nodes can use other linked packages
declared by the enclosing workflow.

`builtin.code` requires an explicit `language` field; the supported value is
`cel`. Input names have explicit type declarations, while output names and expressions live in `code`. The CEL checker
infers each output port type from its expression:

```json
{
  "language": "cel",
  "inputs": {"amount": "int"},
  "code": {"doubled": "amount * 2"}
}
```

The common input and output port contract is language-independent. A future backend can interpret its `code` payload
without changing existing CEL definitions.
CEL input types include `int`, `uint`, `double`, `bool`, `string`, `null`, `any`, `object`, `array`, and nested
`{"list": T}` or `{"map": T}` descriptors. Maps have string keys; values must satisfy the declared element type.
`any` accepts any JSON value, `object` accepts JSON objects, and `array` accepts JSON arrays. Dynamic contents may be
heterogeneous. For example, `{"list":"object"}` supports records containing nested objects, lists, and scalars.
The checker reflects dynamic results as `Any`, `List(Any)`, or `Map(Any)` while retaining concrete types where known.
Concatenating two `List(Object)` inputs with `left + right` infers `List(Map(Any))`, compatible with `List(Object)`.
`number`, `nullable`, `usize`, and `float` remain unsupported Code input descriptors.

Build validation parses and type-checks every CEL output expression, including nodes on inactive branches, without
evaluating it. Output port types are inferred from the checked expression. Unknown names, incompatible operations,
and result types outside the JSON port contract fail before executable installation. Explicit `dyn(...)` is accepted;
dynamic operations and broad-to-concrete connections retain runtime checks. A dynamic result is not proof that its
contents satisfy a downstream record's field contract. CEL compilation produces a checked AST for in-process evaluation; it does not generate native machine code.

At execution, Code converts each declared JSON input to its CEL type using the runtime's lossless numeric rules.
`int` accepts signed 64-bit values, including exactly integral floating inputs; `double` accepts finite floating values
and integers exactly representable in `f64`. Fractions, range overflow, precision loss, and negative-zero-to-integer
conversion fail instead of silently rounding. `null` requires a present null value. Lists
and maps are recursive and follow their declared types; dynamic members may be heterogeneous, and map keys are strings.
Each output expression uses the same input bindings,
and outputs cannot refer to one another. CEL evaluation errors and values that cannot be represented as the inferred
JSON type fail the node. Errors identify the Code input or output and a JSON Pointer path for nested values. The
workflow publishes no Code outputs if any expression fails. A skipped Code node does not evaluate expressions.

Dynamic conversion preserves stored JSON numbers: signed-range integers use CEL Int, larger unsigned integers use
CEL UInt, and floating-point numbers retain their representation, including negative zero. Declared `uint` inputs
use the runtime's lossless unsigned conversion rules. Missing object fields stay absent; null remains explicit data.
Dynamic results are checked recursively and cannot contain bytes, timestamps, durations, non-finite numbers,
non-string map keys, or embedded evaluation errors.

Code explicitly marks every output secret when any supplied input contains a secret, including nested secrets.
This conservative policy also marks independent or constant outputs secret. Business JSON values remain unchanged;
snapshots and diagnostic value formatting use existing redaction. Public inputs alone produce public outputs.
Code does not preserve internal payload identity or provide fine-grained field sensitivity tracking through CEL.

To convert text explicitly, declare a string input and call `int(text)` or `double(text)` in the expression.
The checker infers `Int64` or `Float64` outputs. Integers must fit signed 64-bit range; doubles can use decimal
or scientific notation and must produce a finite JSON number. Invalid numeric text fails the node.
For example, a readline output connected to input `text` can use:

```json
{
  "language": "cel",
  "inputs": { "text": "string" },
  "code": { "number": "int(text)" }
}
```

In addition to the CEL standard library, the environment enables the standard CEL strings extension (`charAt`,
`indexOf`, `lastIndexOf`, `lowerAscii`, `upperAscii`, `replace`, `split`, `substring`, `trim`, `reverse`, `format`,
`join`, and `strings.quote`), list methods (`slice(start, end)`, `flatten()`, `distinct()`, `sort()`, and `sum()`),
and `json.encode(value)`. `slice` checks `0 <= start <= end <= size(list)`, `flatten` requires list elements to be
lists, `distinct` preserves first-seen order under CEL equality, `sort` requires a homogeneous list of `int`, `uint`,
`double` (without `NaN`), `string`, or `bool`, `sum` computes a checked signed 64-bit total over `list<int>` (`0` when
empty), and `json.encode` serializes JSON-representable values under the same 16-level nesting bound.

Expression length, serialized input and output size, and collection size are unbounded. Type descriptors and values
are limited to 16 nesting levels, which bounds recursive conversion work. CEL evaluation runs in-process without a
hard CPU or memory sandbox.

Run the complete [scalar example](../examples/cel-scalar.json) or [typed-list example](../examples/cel-list.json)
with the [repository development commands](compiling.md#repository-development). They produce `{"doubled":42}`
and `{"doubled":[2,4]}` respectively. Replace the examples' local package paths with published package versions
when compiling outside the checkout.

### Assertions

`builtin.assert` uses the same structured `condition` as [IfElse](#if-else-if-and-else): `source`, `operator`,
and an optional comparison `value`. It succeeds when the condition matches and fails execution with its configured
static `message` otherwise. Invalid conditions fail at build time; unavailable comparison operands and evaluation
errors fail execution with source, path, and operator context. Diagnostics do not include source values. Keep secrets
out of the static message.

Assert has no input or output ports. Condition references must name an explicit upstream output and do not add execution
dependencies. In version `2026-10-19`, use node-success edges to order the producer, assertion, and subsequent Task:

```json
{
  "nodes": [
    {
      "id": "validate",
      "kind": "builtin.assert",
      "config": {
        "condition": {
          "source": {"output": "check.result", "path": "/valid"},
          "operator": "eq",
          "value": true
        },
        "message": "current identity is inconsistent"
      }
    }
  ],
  "edges": [
    {"from_node": "check", "to_node": "validate"},
    {"from_node": "validate", "to_node": "continue"}
  ]
}
```

This fragment assumes `check.result` contains a `valid` field and `continue` is another Task in the same scope.
All IfElse operators, JSON Pointer rules, numeric comparisons, and existence semantics apply to Assert. Use Code for
compound expressions, then assert its boolean result with `eq` and `value: true`.
An assertion on a skipped branch is itself skipped and does not activate its success dependents.

### Parameters

`builtin.parameters` declares typed inputs shared by runner arguments, environment variables,
and configured defaults. Environment and default sources require a top-level initial node,
without incoming data or execution dependencies; Loop and Iteration bodies cannot declare these sources.
Without environment or default sources, the node may consume upstream inputs and apply its
`secret` policy at that boundary. Only initial nodes expose their inputs as workflow startup parameters.

```json
{
  "id": "params",
  "kind": "builtin.parameters",
  "config": {
    "parameters": {
      "token": {"type": "string", "env": "API_TOKEN", "secret": true},
      "endpoint": {
        "type": "string",
        "env": "SERVICE_URL",
        "default": "https://example.com",
        "secret": false
      },
      "timeout": {"type": "uint", "default": 30, "secret": false}
    }
  }
}
```

Each parameter declares an input and a same-name output with the configured type.
Connect `params.token` or `params.timeout` directly to downstream inputs. The parameter
map and its names must be nonempty. Types use the ordinary port descriptors, including
`bool`, `int`, `uint`, `string`, `{"list": "int"}`, and `{"nullable": "string"}`.
Unknown configuration fields and defaults that do not match their declared type are rejected.

```sh
./workflow --params.endpoint https://override.example --params.timeout 60
./workflow --inputs '{"params.timeout":60}'
./workflow --inputs-file parameters.json
./workflow --node params --params.timeout 60
```

For each parameter, resolution uses an explicitly supplied argument first, then its named
environment variable, then its default. If none is available, execution fails before any
node runs. Explicit null and empty strings count as supplied values. A present but invalid
argument or environment value fails without falling back. Strings retain their text;
other environment values use the same JSON conversion as named CLI arguments, including
`null` for nullable strings. Environment names must be nonempty and contain neither `=`
nor NUL. Non-Unicode values fail, and the combined environment text read per invocation is
limited to 1 MiB. Unlisted variables are never read.

Runtime input binding resolves sources and validates all parameters before invoking nodes.
Runner parsing and manifest inspection do not read the environment; each execution reads
its own process environment. In-memory, finite, streaming, and isolated node execution use
this same binding path. Manifests with source or secret bindings use startup interface
version `2026-10-16`; interfaces without bindings retain version `2026-10-11`.

`secret` defaults to `true` for each parameter and applies to every source. Values are marked
before input snapshots, then retain their markers through the node's matching outputs.
Set `secret` to `false` for public parameters. Downstream access and business serialization
retain original values; observation shows `[REDACTED]`. Configured defaults are embedded in
the workflow and manifest, so credentials should come from arguments or environment variables.
See [secret runtime values](observability.md#secret-runtime-values) for propagation rules.
Nodes that support [configuration templates](#configuration-templates) can consume these outputs directly.

### Configuration templates

Providers explicitly enable templates for execution-time configuration fields. LLM and DeepSeek configuration
and Flow constants' `config.inputs` support them; structural settings such as parameter declarations,
node ports, and Loop bodies remain static.

| Configuration value | Meaning |
| --- | --- |
| `{"$ref": "params.model"}` | Read an output, preserving its JSON type and secret metadata |
| `{"$ref": "params.settings", "path": "/models/0"}` | Select a subtree using JSON Pointer |
| `{"$template": "model-{{ params.name }}"}` | Interpolate string outputs into a string |
| `{"$template": "{{ params.settings#/models/0 }}"}` | Interpolate a selected subtree |
| `"{{ params.name }}"` | Ordinary literal string; it is not evaluated |

References in provider configuration name complete output IDs. The producer must be an ancestor through an input
reference or execution dependency; a template does not add an implicit dependency. References remain within the existing scope and message-domain
boundaries. Compilation rejects unknown outputs and missing dependencies. Execution rejects missing or skipped
values, missing paths, and incompatible field types. Interpolation accepts strings without implicit conversion;
use a whole-value reference for numbers, booleans, arrays, or objects. JSON Pointer uses `~0` for `~` and `~1` for `/`.

Templates are parsed during preparation and resolved on every invocation. Neither compilation nor manifest
inspection reads parameter sources. Whole-value references retain the selected value's sensitivity; interpolated
strings become secret if any selected value is secret. Use `secret: true` on credential parameters so their inputs
and outputs are also redacted. Literal configuration and parameter defaults remain embedded in workflow artifacts.

### LLM configuration and conversation values

The opt-in `mfn-llm` package registers `builtin.llm`, a combined node producing one authoritative terminal result, optional text deltas, and completed tool-call events:

| Direction | Port | Type | Required |
| --- | --- | --- | --- |
| Input | `messages` | `List(Object)` | Yes, nonempty |
| Input | `tools` | `List(Object)` | No, defaults to `[]` |
| Input | `tool_results` | `List(Object)` | No, defaults to `[]`; appended after `messages` in this request |
| Output | `message` | `Object` | When text or tool calls are available; omitted on captured failure |
| Output | `text` | `string` | Yes |
| Output | `tool_calls` | `List(Object)` | Yes |
| Output | `outcome` | `string` | Yes |
| Output | `status` | `string` | Yes; `succeeded` or `failed` |
| Output | `usages` | `List(Object)` | Yes; accounting for this model call, including captured failures |
| Output | `error` | `string` | On captured failure |
| Output | `usage` | `Map(Int64)` | No |
| Output | `finish_reason` | `string` | No |
| Output | `metadata` | `Map(Any)` | No; currently omitted |
| Stream output | `delta` | `Object` | On text emissions |
| Stream output | `tool_call` | `Object` | On completed tool-call emissions |

The `delta` payload contains `text` and `model_call_id`. A connected graph edge or selected native output
selects one streaming request; an unconsumed invocation sends one ordinary request and emits nothing.
There is no per-node streaming flag or fallback request. The terminal assistant message, text, finish reason, and usages
come from the completed provider response. Delivered prefixes remain provisional on failure or cancellation.

The [answer-and-title example](../examples/chat-title-flow.json) declares only the answer as public:

```json
"outputs": [{"name": "answer", "node": "model", "port": "delta"}]
```

Selecting the answer delta infers streaming execution and ordinary JSONL output. The title call stays terminal-only,
and final `usages` includes both calls when title generation runs. A finite workflow selecting only terminal
ports keeps ordinary JSON execution. Distinct actual model calls carry their own `model_call_id`.
Generated text and SSE framing have no client-side byte limits.
The request deadline bounds provider setup and reads. Emission waits follow native backpressure and stop
when the consumer fails or the host cancels.
Sparse and absent usage stay sparse or absent; omitted counters are never synthesized as zero.

Each message has required string fields `role` and `content`. Roles are `system`, `user`, `assistant`,
and `tool`. System and user messages require nonempty text. Assistant messages can contain text,
`tool_calls`, or both; tool results carry `tool_call_id`. See [LLM tool calls](#llm-tool-calls).

The Rust `ChatMessage` enum has `System`, `User`, `Assistant`, and `ToolResult` variants, encoded with
the same JSON `role` tags. Only `Assistant` carries `tool_calls`; `ToolResult` requires `tool_call_id`
and `content`. Every variant accepts optional application `metadata`; cross-role fields are rejected.

The node encodes `messages` in its existing order, followed by the explicitly supplied `tool_results`.
It has no `prompt`, `system`, or `history` input ports and does not synthesize conversation turns.
Include system instructions and the current user or assistant tool-call message in `messages` explicitly.
The output `message` contains only the current assistant response; `text` and
`tool_calls` are projections of that response. There is no updated-history output. A response with neither
text nor completed tool calls also omits `message`, so a truncated empty response cannot be appended as an invalid assistant entry.

Conversation composition belongs to the Flow. New message maps use CEL `dyn(...)` when combined with
existing messages so inference preserves heterogeneous fields such as nested metadata and tool calls. The chat examples use `builtin.code` to prepend optional
system instructions and append the current user prompt before invoking the model. The Loop examples
append the returned `message` to their history variable with a separate code node. On a captured failure,
the missing `message` skips that append operation and leaves the loop's history unchanged.

Static configuration has this shape:

```json
{
  "model": "example-model",
  "base_url": "https://api.openai.com/v1",
  "api_key_env": "OPENAI_API_KEY",
  "user_agent": "my-agent/1.0",
  "temperature": 0.2,
  "max_tokens": 256,
  "timeout_ms": 300000
}
```

`model` is required and nonblank. Defaults are the OpenAI API prefix, `OPENAI_API_KEY`, a 300000 millisecond deadline,
and `User-Agent: miniflow/<version> (<os>; <arch>)` (`mfn_llm::default_user_agent()`).
Generated text has no client-side byte limit. Optional `user_agent` must be a public, nonblank, trimmed visible-ASCII
HTTP header value; omitting it or resolving it to `null` uses the default `User-Agent`. Optional `temperature` must be finite and between 0 and 2; optional `max_tokens`
must be positive. Supplied numeric fields cannot be null. Deadlines must be positive integers.
`base_url` is an HTTP or HTTPS API prefix without embedded credentials, query, or fragment. Configuration rejects
unknown fields, including `stream` and provider-specific request overrides. Literal credentials are rejected.

`model`, `base_url`, `user_agent`, `temperature`, `max_tokens`, and `timeout_ms` also accept configuration
templates (including `{"$ref": "%portal.user_agent"}` with an explicit `%portal.user_agent` prerequisite edge). Use `api_key` with a runtime reference to supply credentials from a parameter; it cannot be combined
with `api_key_env`. The latter remains a literal environment-variable name for existing workflows. A resolved
empty `api_key` omits the `Authorization` header, so OpenAI-compatible endpoints without authentication can be
used; `api_key_env` still requires a nonempty environment value.

```json
{
  "model": {"$ref": "params.model"},
  "base_url": {"$ref": "params.base_url"},
  "api_key": {"$ref": "params.api_key"},
  "temperature": {"$ref": "params.temperature"},
  "max_tokens": {"$ref": "params.max_tokens"}
}
```

The [parameter-driven example](../examples/llm-parameters.json) declares these parameters and connects
`params.messages` to `chat.messages`, establishing the dependency for all configuration references to `params`.

```sh
mf compile examples/llm-parameters.json --output ./configured-chat
./configured-chat --params.model your-model --params.messages '[{"role":"user","content":"Hello"}]'
```

Set `OPENAI_API_KEY` in the execution environment, or leave the `api_key` parameter empty for a keyless
endpoint. Override the endpoint with `--params.base_url` or other public
settings through their named arguments. Argument values take precedence over parameter environment fallbacks.
The same prepared node can execute with different credentials, models, endpoints, and limits on subsequent runs.

`mfn_llm::validate_config` checks literal settings and template syntax without looking up credentials, creating clients or runtimes,
or contacting the endpoint. Value structs use the runtime's nested object codecs, so malformed messages have indexed
diagnostics. Optional output metadata is omitted when absent rather than encoded as JSON null. The package's optional
`tokio` feature forwards the workflow-managed backend; its native HTTP transport still depends on Tokio with that
feature disabled.

#### Read-only model discovery and metadata lookup

`mfn-llm` also registers the read-only task nodes `llm.model_info` and `llm.list_models`, and exports
`mfn_llm::query_model_info` and `mfn_llm::list_models` for querying provider-advertised models from
`GET {base_url}/models`.

Configuration uses the same connection and credential contract as `builtin.llm`: optional `base_url`
(default `https://api.openai.com/v1`), one of `api_key_env` (default `OPENAI_API_KEY`) or a runtime `api_key`
template, optional `user_agent` (default `miniflow/<version> (<os>; <arch>)`; `null` also uses the default),
`timeout_ms` (default `60000`), and `capture_errors` (default `false`). `llm.model_info` additionally
requires `model`; `llm.list_models` rejects `model`. Preparation performs no network I/O or credential lookup, and
execution sends at most one request with redirects and retries disabled.

`llm.model_info` outputs:

| Direction | Port | Type | Required |
| --- | --- | --- | --- |
| Output | `status` | `string` | Yes; `succeeded`, `not_found`, or `failed` |
| Output | `model` | `string` | Yes |
| Output | `info` | `Object` | Yes; normalized `id` plus optional `name`, `owned_by`, `created_at`, `context_window`, and `max_output_tokens` |
| Output | `context_window` | `Int64` | When advertised by the provider; skipped otherwise |
| Output | `max_output_tokens` | `Int64` | When advertised by the provider; skipped otherwise |
| Output | `error` | `string` | On captured failure |

`llm.list_models` outputs:

| Direction | Port | Type | Required |
| --- | --- | --- | --- |
| Output | `status` | `string` | Yes; `succeeded` or `failed` |
| Output | `models` | `List(Object)` | Yes; normalized `ModelInfo` entries in provider order, deduplicated by `id` (empty on captured failure) |
| Output | `error` | `string` | On captured failure |

Across OpenAI-compatible dialects, `context_window` is normalized from the first positive integer among
`context_window`, `context_length`, `max_context_length`, `max_model_len`, `max_input_tokens`, and
`top_provider.context_length`; `max_output_tokens` is normalized from `max_completion_tokens`, `max_output_tokens`,
`top_provider.max_completion_tokens`, and `top_provider.max_output_tokens`. Providers such as OpenAI and DeepSeek omit
window limits from `/models`, so `info` is always emitted without skipping and downstream CEL nodes can fall back with
`has(info.context_window) ? info.context_window : 128000`.

Preparation and manifest inspection do not read the credential environment variable or contact the provider.
Execution resolves templates or reads the credential variable for each invocation, so credential rotation does not require recompiling a workflow.
An empty resolved `api_key` sends the request without an `Authorization` header; a missing or empty
`api_key_env` value still fails before the request.
Requests use Chat Completions at the configured prefix's `/chat/completions` route; `OPENAI_BASE_URL` does not override
that configured endpoint. The node reuses a configured HTTP client, disables redirects and automatic retries, and
disables idle connection pooling so prepared nodes can outlive earlier workflow-managed reactors.
Each invocation enforces its resolved deadline through the runtime future driver; the shared client retains no
invocation-specific credentials, endpoint, or deadline.

The node retains no conversation state and performs no transcript assembly or trimming. Caller-owned
messages are never echoed as history. A successful invocation produces one assistant message containing
its text and tool calls. Unsupported roles and response content fail explicitly. A nonempty reply
truncated at its token limit retains the `length` reason.

`usage` contains available `input_tokens`, `output_tokens`, and `total_tokens` counters; unreported counts do not become
zero. Compatible services reporting partial wire usage are adapted without changing Rig's message protocol. Unknown
finish reasons retain their provider value. Select optional metadata as optional workflow outputs when a provider may
omit it. Credential and provider errors retain typed sources while diagnostic display omits credential values and
arbitrary remote bodies.

The deadline covers setup and waiting for a terminal reply, with deadline and cancellation checks before returning
converted data. Cancellation fails the invocation. Captured request failures return status and usage without a `message`. Synchronous setup and conversion cannot
be forcibly preempted. Workflow concurrency limits bound invocations; waiting on the model still occupies a synchronous
workflow thread. Async hosts use a blocking thread for synchronous workflow entry points.

The [terminal example](../examples/llm-terminal.json) accepts a complete startup `messages` list.
The [Loop example](../examples/llm-loop.json) explicitly builds requests and accumulates replies for two turns.
Choose an available model in each example's configuration and set `OPENAI_API_KEY` in the execution environment.
An OpenAI-compatible endpoint can be selected with `base_url`. Compilation does not need the key:

```bash
mf compile examples/llm-terminal.json --output ./chat
./chat --chat.messages '[{"role":"system","content":"Answer briefly"},{"role":"user","content":"Hello"}]'
mf compile examples/llm-loop.json --output ./conversation
./conversation --repeat.prompt 'Continue the conversation' --repeat.history '[]' --repeat.text ''
```

To continue, append the returned `message` and the next user message to your own list, then pass that list
as `chat.messages`. The Loop example expresses these operations explicitly with code and assignment nodes.

### DeepSeek web search and fetch

The opt-in `mfn-deepseek` package registers `builtin.deepseek.search` and `builtin.deepseek.fetch`.
They call the [DeepSeek Search and Fetch APIs](https://api-docs.deepseek.com/zh-cn/guides/search),
with one JSON POST per node invocation and no implicit model call. Declare the package in the Flow's
`dependencies` and use either kind independently. The [Search example](../examples/deepseek-search.json)
and [Fetch example](../examples/deepseek-fetch.json) are complete parameter-driven Flows.

Both nodes accept this configuration:

```json
{
  "base_url": "https://api.deepseek.com",
  "api_key_env": "DEEPSEEK_API_KEY",
  "timeout_ms": 60000
}
```

The shown values are the defaults. `base_url` is an HTTP or HTTPS prefix without embedded credentials,
query, or fragment; the node appends `/v1/tools/search` or `/v1/tools/fetch`. `timeout_ms` must be a
positive integer and bounds provider setup and response reads. Unknown configuration fields are rejected.

`base_url` and `timeout_ms` accept configuration templates. Use `api_key` with a runtime reference instead
of `api_key_env` to supply a parameter credential; literal credentials are rejected, and the two credential
sources cannot be combined. A resolved empty `api_key` omits the `Authorization` header, while a missing or
empty `api_key_env` value still fails before the request. For example:

```json
{
  "base_url": {"$ref": "params.base_url"},
  "api_key": {"$ref": "params.api_key"},
  "timeout_ms": {"$ref": "params.timeout_ms"}
}
```

The Search node has these input ports:

| Port | Type | Required | Meaning |
| --- | --- | --- | --- |
| `query` | `string` | Yes | 1–128 Unicode characters and not all whitespace |
| `count` | `uint` | No | 1–50, defaults to 10 |
| `ori_question` | `string` | No | Original user question, 1–128 characters |
| `localization` | `string` | No | IP address used to prefer localized results |
| `need_content` | `bool` | No | Whether results include page content, defaults to `false` |

Its required `results` output is `List(Object)`. A search without matches succeeds with `[]`. Every result
contains `rerank_score`, `title`, `url`, `snippet`, `summary`, `content`, `site_name`, `site_icon`, `date`,
and `authority`. The site name, icon, and date are nullable strings and remain explicit JSON `null` when
DeepSeek does not supply them. Other fields retain their API values, including an empty `content` string.

The Fetch node accepts a required string `url` and returns required string outputs `title` and `content`.
The URL can have at most 8192 characters, must be an absolute HTTP or HTTPS URL with a host, and cannot
contain a username or password. `content` preserves the returned Markdown; an unavailable title remains
an empty string as reported by the API.

Input validation happens before credential resolution and network I/O. Compilation and preparation do not
read credentials or contact DeepSeek. Redirects are not followed, requests are not automatically retried,
and HTTP errors, malformed responses, deadlines, or cancellation fail the invocation without publishing
node outputs. Retry policy belongs to the enclosing Flow or host, which can account for the API's per-request
billing and status-specific retry guidance.

Checked Search/Fetch input errors, non-success HTTP statuses, and expiry of the node's own
`timeout_ms` deadline use `NodeExecutionError::BusinessFailed` with a typed source. A standalone
node or ordinary Call still fails without outputs. Packed Router/tool calls deliver these failures
as tool-result errors, so the Agent can choose another query or URL and produce a terminal answer
that retains the failed call in its transcript. Cancellation, other runtime failures, configuration,
credential lookup, transport errors, and response-decoding failures remain execution errors. The
HTTP client never retries automatically; any further tool request must come from the model or
caller Flow.

### MCP Streamable HTTP client

The opt-in `mfn-mcp` package registers `builtin.mcp.list_tools` and `builtin.mcp.call_tool` using
the official Rust MCP SDK (`rmcp`) over the Streamable HTTP transport. Declare `mfn-mcp` in the
Flow's `dependencies` to link it. See [the standalone MCP call example](../examples/mcp-call.json)
and [the MCP chat Agent example](../examples/chat-mcp-flow.json).

Both nodes accept this configuration:

```json
{
  "endpoint": "https://mcp.example.test/mcp",
  "token_env": "MCP_TOKEN",
  "headers": {
    "X-Tenant": "acme"
  },
  "timeout_ms": 30000,
  "capture_errors": false
}
```

`endpoint` must be an absolute HTTP or HTTPS URL without embedded credentials or fragments and
accepts configuration templates. `token` and `token_env` are mutually exclusive: `token` requires a
runtime template reference (literal credentials are rejected), and `token_env` requires a literal
environment-variable name read only during execution. `headers` accepts custom non-reserved HTTP
headers (individual values or the whole map may use templates); `Authorization`, `Accept`,
`Content-Type`, `Host`, `Mcp-Session-Id`, `Mcp-Protocol-Version`, and `Last-Event-Id` are rejected.
HTTP redirects and automatic retries are disabled. Preparation performs no network I/O or
credential reads.

`builtin.mcp.list_tools` paginates `tools/list` to completion, applies optional `allowed_tools` and
`denied_tools` filters against original MCP names, normalizes exported tool names into valid
1–64 character LLM tool names with optional `name_prefix`, and fails on sanitized name collisions
or non-object schemas. When optional `dispatcher` is supplied, it also emits `routes` ready to pass
to `mf-chat.agent`'s `params.dynamic_tool_routes` alongside `definitions` for `params.dynamic_tools`.

`builtin.mcp.call_tool` is a `TypedTaskStreamNode`: when its `progress` stream is connected, it
attaches a `progressToken` and forwards MCP `notifications/progress` updates incrementally. Server
tool results with `isError: true` return normally with `status: "tool_error"` and `is_error: true`
so an Agent can recover. Setting `capture_errors: true` also converts recoverable MCP protocol,
transport, and timeout failures into `tool_error` outputs, while workflow cancellation and output
publication errors always abort execution.

### LLM tool calls

The existing `builtin.llm` node accepts optional `tools` and `tool_results` inputs, each defaulting to `[]`. Each execution
still makes exactly one OpenAI-compatible Chat Completions request. The node does not execute tools,
repeat requests, or expose `tool_choice`. Supply system instructions, previous exchanges, and the
current user or assistant tool-call message through `messages`. Supply current execution results
through `tool_results`, or include them as role tool messages in the conversation.

The public Rust contracts are exported by `mfn_llm`:

| Type | Fields | Direction |
| --- | --- | --- |
| `ToolDefinition` | `name: String`, `description: String`, `input_schema: ValueRef` | `tools` input |
| `ToolCall` | `id: String`, `name: String`, `arguments: ValueRef` | `tool_calls` output and assistant messages |
| `ToolResult` | `tool_call_id: String`, `content: String` | `tool_results` input |
| `ToolCallEvent` | `model_call_id: String`, `call: ToolCall` | `tool_call` stream output |
| `ToolCallDelta` | `model_call_id: String`, `index: UInt`, `arguments: String`, optional `id` and `name` | `tool_call_delta` stream output |

Each tool definition contains `name`, `description`, and `input_schema`. Names must be unique and
contain 1-64 ASCII letters, digits, underscores, or hyphens. The schema must be an object with
`type: object`; its remaining JSON Schema semantics are passed to the provider. Generated arguments
are parsed as JSON but are not validated against that schema by this node. Malformed argument JSON
fails the response instead of producing an executable tool call.

For example, pass these inputs to the [tool example](../examples/llm-tools.json):

```json
{
  "model.messages": [{"role": "user", "content": "Look up orders 42 and 43."}],
  "model.tools": [
    {
      "name": "lookup_order",
      "description": "Look up an order by its ID",
      "input_schema": {
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "required": ["id"],
        "additionalProperties": false
      }
    }
  ]
}
```

```sh
mf compile examples/llm-tools.json --output ./tool-call
OPENAI_API_KEY=... ./tool-call --inputs-file inputs.json
```

The `message` output contains the current assistant response. Two required projections support routing:

| Output | Meaning |
| --- | --- |
| `tool_calls` | Ordered calls, each with `id`, `name`, JSON `arguments`; `[]` when absent |
| `outcome` | `completed`, `tool_calls`, `truncated`, `refused`, `incomplete`, `context_overflow`, or `failed` |

`status: succeeded` means the request produced a valid response, including a tool request. Only
`outcome: tool_calls` identifies a complete batch for caller-managed dispatch. Tool-only responses
have empty `text`. `truncated` represents the output length limit, `refused` represents provider
content filtering, and `incomplete` represents no usable answer or an unrecognized finish reason
without tool calls. With `capture_errors`, a provider error with code `context_length_exceeded`
returns `context_overflow`; other captured failures return `failed`. Both have failed status. Plain requests without tools
retain their existing rejection of empty text and unsolicited tool calls.

The returned `message` contains only the current assistant response. Its `content` is a string,
which may be empty for a tool-only reply, and `tool_calls` contains the requested calls:

```json
{
  "role": "assistant",
  "content": "",
  "tool_calls": [
    {"id": "call_123", "name": "lookup_order", "arguments": {"id": "42"}},
    {"id": "call_124", "name": "lookup_order", "arguments": {"id": "43"}}
  ]
}
```

Execute calls outside the node. Append the returned assistant `message` to the caller-owned
conversation and pass a matching result for each call through `tool_results`. Each result needs only
the call's `id` as `tool_call_id` and the result text as `content`:

```json
{
  "tool_call_id": "call_123",
  "content": "Order 42 has shipped."
}
```

For the returned batch above, the complete second invocation of `llm-tools.json` can return results in reverse order:

```json
{
  "model.messages": [
    {"role": "user", "content": "Look up orders 42 and 43."},
    {
      "role": "assistant",
      "content": "",
      "tool_calls": [
        {"id": "call_123", "name": "lookup_order", "arguments": {"id": "42"}},
        {"id": "call_124", "name": "lookup_order", "arguments": {"id": "43"}}
      ]
    }
  ],
  "model.tool_results": [
    {
      "tool_call_id": "call_124",
      "content": "Order 43 is being processed."
    },
    {
      "tool_call_id": "call_123",
      "content": "Order 42 has shipped."
    }
  ],
  "model.tools": []
}
```

Use the actual assistant `message` and call IDs from the first invocation. `tools` declares the tools
available for the current request; it does not carry results. This example disables further tool calls
while asking for the final answer. Historical calls remain valid when their definitions are absent
from the current `tools` list. To allow more calls, supply the desired definitions again.

The request order is exactly `messages` followed by `tool_results` encoded as role tool messages.
The adapter does not insert an assistant call or user prompt, reorder results, or modify the input lists.
Both inputs share one pending-call validator: an ID answered in `messages` cannot be answered again
in `tool_results`. Results may be split across the inputs, but every pending call must be answered
before sending the request. Results cannot repair an earlier incomplete exchange inside `messages`.

One assistant message can contain multiple calls, including repeated calls to the same tool with
different arguments. Keep that message intact and return one result per call ID. Results may arrive
in a different order; matching uses IDs rather than tool names or list positions. The current
`OpenAIConfig.chat` adapter uses Rig's `Message::tool_results(Vec<ToolResult>)` for an explicit batch;
its Chat Completions encoder emits a separate role tool message for each result, after the single
assistant message containing all calls. This follows the
[OpenAI function-calling protocol](https://developers.openai.com/api/docs/guides/function-calling).
`tool_results` is a node input, not an extra field in the provider's HTTP request.

`tool_results` is a normal list input and can receive an upstream node's output through a data binding:

```json
"inputs": {
  "messages": {"$ref": "conversation.messages"},
  "tool_results": {"$ref": "execute_tools.results"}
}
```

Here `conversation` and `execute_tools` are caller-defined producers; `execute_tools` produces
`List(Object)` results and is not a built-in executor.
For subsequent turns, the caller persists these results as role tool messages along with the assistant
responses. Rust callers can convert `ToolResult` into `ChatMessage::ToolResult` with `.into()`. The node does not
return or retain an updated transcript; sending the same results again in both inputs is an error.

`content` must be a string. Serialize structured results once, for example
`"content": "{\"id\":\"42\",\"status\":\"shipped\"}"`; empty strings are also accepted. Execution errors can
use caller-defined text or JSON encoded as a string, such as
`"content": "{\"error\":{\"code\":\"not_found\",\"message\":\"Order 42 does not exist\"}}"`.
There is no separate `is_error` protocol field. These messages retain the original call ID and let
the model interpret the result. Application metadata is preserved by the caller and omitted from
provider requests.

Call IDs must be nonblank and unique within the supplied messages. Every call requires exactly one
result before subsequent user text, another assistant message, or the next request. Results can
arrive in any order. Unknown, duplicate, or missing results fail before network I/O. The tool name is
resolved from the matching assistant call. This node imposes no execution or retry policy.

The node uses `OpenAIConfig.chat` and encodes text, function calls, and tool results from these inputs.
Provider reasoning blocks are ignored, as in the original text-only node. Reasoning replay and
cross-provider continuation state are outside this contract. Application `metadata` remains separate
and is not sent to the provider.

The stream exposes `delta` for text, `tool_call_delta` for raw argument fragments, and `tool_call`
for each completed model-generated call. The text payload remains `{text, model_call_id}`. Raw
fragments are forwarded from SSE before Rig assembles the call, keyed by model call and provider tool
index within the primary choice. An ID or name sent without arguments is still forwarded as a hint,
with an empty `arguments` string. The node does not parse or reconstruct fragments as JSON. A completed event
still has `{model_call_id, call}`, where `call` matches one terminal `tool_calls` entry. Neither
stream implies tool execution; a later failure or truncation can invalidate the batch. Use terminal
`outcome` to decide whether to dispatch.

Each emission produces one stream port and skips the other stream ports. Select them as optional
workflow outputs when observing mixed text/tool responses, for example:

```json
[
  {"name": "text_delta", "node": "model", "port": "delta", "optional": true},
  {"name": "tool_call", "node": "model", "port": "tool_call", "optional": true},
  {"name": "tool_call_delta", "node": "model", "port": "tool_call_delta", "optional": true},
  {"name": "outcome", "node": "model", "port": "outcome"},
  {"name": "tool_calls", "node": "model", "port": "tool_calls"}
]
```

Selecting a stream port enables native streaming execution. Ordinary downstream nodes connected to
one stream port are skipped on emissions from the other port. Tool-only responses emit no empty text
deltas; their first tool-call delta emits the request's single first-output observation. Incomplete
or malformed arguments do not produce a completed tool event. Usage, deadlines, cancellation, and error capture retain the same contracts as text calls.
Cancellation and publication failure remain execution failures even with error capture enabled.
This interface supports text and function tools, not media inputs.

## Workflow variables

Version `2026-11-13` adds typed mutable state to ordinary finite Flows, without requiring a Loop.
The [variables example](../examples/variables.json) returns `{"count":7,"observed":7}` by default:

```sh
mf compile examples/variables.json --output ./variables
./variables --params.value 42
```

Declare variables as a definition-level field, beside `nodes`:

```json
{
  "variables": [
    {"name": "count", "type": "int", "initial": 0},
    {"name": "answer", "type": {"nullable": "string"}, "initial": null}
  ]
}
```

This is authored data, not a node. The compiler injects the synthetic `%root` source that exposes
one output per variable, with no inputs and no intrinsic `index`. Do not add a `%root` node or an
`workflow.variables` node; neither name can be registered as a provider kind. The list must be nonempty, with
unique nonblank names and compatible `initial` literals. Every variable requires an `initial` field,
even when its value is null; an omitted field is not an implicit null. Types use the shared port
descriptor grammar. Startup parameters remain ordinary initial node inputs; use an assignment to
apply a supplied parameter to a variable.

Use `workflow.assign` to overwrite a declared variable:

```json
{
  "id": "assign",
  "kind": "workflow.assign",
  "config": {"variable": "count"},
  "inputs": {"value": {"$ref": "params.value"}}
}
```

Its required `value` input is typed as the target variable; successful assignment publishes `done`.
A skipped assignment preserves the previous value and skips `done`. Invalid values fail before the
write is committed, including when the source has a broader type. Native values and secret metadata
are preserved. Initial literals do not specialize the declared variable type for later reads.

Reads use the synthetic source's current output, for example `%root.count`. **A reader that needs an
updated value must explicitly depend on `assign.done`**, in addition to its data binding:

```json
{
  "from_node": "assign",
  "from_output": "done",
  "to_node": "read"
}
```

Reading the source does not infer a dependency on writers. Already computed ordinary node outputs
are not retroactively updated. Selecting `%root.count` as a workflow output returns the final value.
Assignment controls use output prerequisites, not node-success edges.

State belongs to one Flow invocation and starts fresh on every execution, including when reusing
prepared executors. It is not conversation or persistent session state. Each callable child Flow can
declare its own variables; it cannot implicitly read or mutate its caller's variables. Loop bodies
keep their existing variable declarations and `%loop` source; they can use `workflow.assign` with the
same contract as `workflow.assign`. Read-only Loop and Iteration inputs remain immutable, and
container bodies cannot declare a root `variables` field. Root state does not authorize
`loop.exit`.

Root-state Flow domains execute serially to avoid competing writes. Node-owned parallel work can
still use the bounded worker pool. Autonomous streaming Flows cannot declare root variables; finite
TaskStream execution and callable-child stream forwarding retain their existing contracts. Root
state does not add a Loop frame or change observation paths, and its engine instructions cannot be
run as isolated node targets. `workflow.assign` and the synthetic `%root` source are engine-owned and
require no provider dependency; ordinary nodes such as the example's parameters and identity still
require `mfn-core`.

## Portals

Version `2026-12-02` adds `portals`: named, read-only values supplied by the host and inherited by
descendant calls. Only Flows that read a portal need to declare it. A portal is not a startup input:

```json
{
  "version": "2026-12-02",
  "portals": [
    {"name": "compaction", "type": "object"},
    {"name": "trace", "type": "object", "default": {"enabled": false}}
  ],
  "nodes": [
    {"id": "read", "kind": "builtin.identity", "inputs": {"input": {"$ref": "%portal.compaction"}}}
  ],
  "outputs": [{"name": "policy", "node": "read", "port": "value"}]
}
```

The compiler injects the reserved `%portal` source and rejects an authored node with that ID or kind.
Read `%portal.<name>` like any other source output. Values come from the host through
`ExecutionContext::set_portals` (or `StreamOptions::portals` at stream startup). A nested call
inherits the caller's portals automatically; intermediate Flows need no declaration or forwarding.
Hosted executables receive the same map through [hosted I/O](#optional-hosted-io).

To scope or override portals for a child invocation without mutating the caller or parallel siblings,
add an optional `portals` object to `workflow.call` (static or input-call mode) or to
`builtin.constant` with `type: "flow"`:

```json
{
  "id": "subagent",
  "kind": "builtin.constant",
  "config": {
    "type": "flow",
    "value": {"builtin": "mf-chat.agent"},
    "portals": {
      "compaction": {"enabled": true, "context_window": 32000}
    }
  }
}
```

Portal values accept literal JSON or the same execution-time `$ref` and `$template` expressions as
`config.inputs` (with an explicit dependency on any referenced producer). Overrides apply lexically
to the invoked Flow and its descendants: call-site `workflow.call` portals override Flow-bound
portals, which override portals inherited from the caller context. Passing `null` overrides a
nullable portal locally (for example, disabling inherited `compaction` for one sub-agent).

A declared portal without a supplied value uses its `default` when one is present. Defaults are local
and are not installed for descendants. Without a default, `%portal` skips just that port and nodes
connected to it skip normally. An optional workflow output is then omitted; selecting the skipped
port as a required workflow output fails. Supplied values and defaults must match the declared `type`. Portals are read-only: there is no assignment kind for them, they create no Loop frame,
and they do not change observation paths.

Portals require a finite callable Flow. A container body such as a Loop body cannot declare them, and
the synthetic source cannot be targeted by an edge. Each callable Flow declares the portals it reads,
so the declaration is also the interface a host or test must satisfy.

## Structured Loop

The complete [Loop output example](../examples/loop-outputs.json) below returns `{"count":3}` with
its default step size. It uses `mfn-core` for parameters and the Loop declaration, and `mfn-code`
for the body transformation. `count` starts at zero, `step` is a read-only input, and the body selects
the next `count` at the end of each pass.
The compiler replaces the Loop declaration with an engine-prepared executor. `workflow.assign`,
`loop.exit`, and the synthetic `%loop` source remain engine controls that plugins cannot
register. The outer graph and every Loop body remain acyclic. The engine repeats a body's fixed
execution order instead of adding a graph back edge.

A Loop node's `config` requires a nonempty `variables` list, a `body` using the same Flow definition
grammar, and at least one of `until` or `max_iterations`. Read-only `inputs` are optional. The body's
`version` may inherit the root, and empty `dependencies` may be omitted. The old top-level `loop`
field is not supported. Each variable creates a Loop input and a required Loop output for its final
value; the input is optional when the variable declares an `initial` literal. Loop returns its
variables rather than a second set of child results. A body using version `2026-11-13` or later may select
terminal `outputs` as end-of-pass variable updates; older bodies require empty terminal outputs. The
body reads current values, read-only inputs, and a zero-based `index` through the implicit `%loop`
source. The compiler supplies it; do not declare a `%loop` node in the body. Every body node ID is local
to that body; `%loop` and `index` are reserved there. Cross-scope
edges and implicit reads of outer outputs are rejected. Import an outer value through a Loop input,
including when initializing a nested Loop.

```json
{
  "version": "2026-11-28",
  "dependencies": {
    "core": {"package": "mfn-core", "path": "../crates/builtin-nodes/core"}
  },
  "nodes": [
    {
      "id": "params",
      "kind": "builtin.parameters",
      "config": {
        "parameters": {
          "step": {"type": "int", "default": 1, "secret": false}
        }
      }
    },
    {
      "id": "repeat",
      "kind": "loop.run",
      "config": {
        "max_iterations": 5,
        "inputs": {"step": "int"},
        "variables": [{"name": "count", "type": "int", "initial": 0}],
        "until": {"variable": "count", "operator": "gte", "value": 3},
        "body": {
          "dependencies": {
            "code": {"package": "mfn-code", "path": "../crates/builtin-nodes/code"}
          },
          "nodes": [
            {
              "id": "increment",
              "kind": "builtin.code",
              "config": {
                "language": "cel",
                "inputs": {"count": "int", "step": "int"},
                "code": {"next": "count + step"}
              },
              "inputs": {
                "count": {"$ref": "%loop.count"},
                "step": {"$ref": "%loop.step"}
              }
            }
          ],
          "outputs": [{"name": "count", "node": "increment", "port": "next"}]
        }
      },
      "inputs": {
        "step": {"$ref": "params.step"}
      }
    }
  ],
  "outputs": [{"name": "count", "node": "repeat", "port": "count"}]
}
```

This example is a complete workflow, not a node or body fragment. Its dependency paths assume the
file is saved under `examples/` in this checkout. The body inherits version `2026-11-28` from the
root and declares its own code dependency. Its `outputs` update Loop state; the root `outputs`
select the final result after the Loop completes. With `params.step` set to `2`,
the result is `{"count":4}`: the updated count is checked against `until` after each pass.

Read-only `config.inputs` and per-variable `initial` defaults are supported from version `2026-11-11`.
Read-only inputs must be bound on the Loop node, as `step` is above, and are shared by every pass.
The body reads them through `%loop`; they produce no Loop outputs, and neither `workflow.assign` nor `until` can target them. A variable's `initial` literal supplies its first value, makes that Loop
input optional, and must match the declared type; an explicit input binding overrides the default.

Variable types use the shared port descriptor grammar: `any`, `null`, `bool`, `number`, `int`, `uint`, `usize`, `float`, `double`, `string`, `array`, `object`, and nested `{"list": T}`, `{"map": T}`, or `{"nullable": T}`.
`builtin.code` supports the descriptors documented under [built-in nodes](#built-in-nodes), excluding `number`,
`nullable`, `usize`, and `float`. Initial values, assignments, and final outputs are checked against each variable's
declared type; a broad source is checked at runtime when necessary.

For immediate writes within a pass, `workflow.assign` remains supported; the
[legacy Loop example](../examples/loop.json) demonstrates that form with an explicitly bound initial
value. It takes one required `value` input and produces a `done` control output. A reached assignment
overwrites its target variable; a skipped assignment leaves it unchanged. A later body step that
must read the new value needs an explicit data or control dependency on the assignment.
In version `2026-11-13`, `workflow.assign` supports the same immediate assignment contract inside a
Loop and can also update [workflow variables](#workflow-variables) in a callable Flow.

`loop.exit` has no data ports; when activated by a control dependency, it ends the nearest
Loop immediately and leaves the rest of that pass unvisited. A skipped exit has no effect.
`workflow.assign` and exit steps are invalid outside a Loop.

An active Loop runs at least one pass. Each pass starts with fresh body outputs and skip markers
while variable values persist. After a complete pass, `until` compares a declared scalar variable
with its literal using `eq`, `ne`, `gt`, `gte`, `lt`, or `lte`. Numeric comparisons retain the
existing exact JSON number behavior. A true condition stops the Loop; reaching `max_iterations` also
stops it successfully. If both happen on the same pass, the stop reason is `condition`. Without
`until`, the Loop runs to its maximum unless an exit step runs. A skipped incoming dependency skips
the entire Loop, including all its output ports, without running a pass. Body failure
fails the workflow without publishing partial Loop outputs; completed plugin side effects
are not rolled back.

Without `max_iterations`, the Loop has no pass limit of its own. An explicit `max_iterations` must
be between 1 and 1000. Loops can nest four levels deep. Loop errors identify the scope and
pass index when execution has begun. This feature follows Dify's
[Loop](https://docs.dify.ai/en/cloud/use-dify/nodes/loop) pattern of sequential refinement; Dify's
array [Iteration](https://docs.dify.ai/en/cloud/use-dify/nodes/iteration), export format,
conversation variables, parallel execution, and error-continue modes are separate features.

### End-of-pass variable updates

With body definition version `2026-11-13`, select terminal outputs by variable name instead of adding
assignment nodes. The complete example above selects `increment.next` as `count` in
`config.body.outputs`; it does not also assign `count` with `workflow.assign`.

The receiving Loop must declare each selected name as a mutable variable. After each complete successful
pass, all selected values are validated and applied together, before evaluating `until`. Body reads in that
pass still see the current state, not these pending updates. Unselected variables retain their values.
Use `optional: true` for a selection whose producer may be explicitly skipped; that also retains the
variable. Required skipped selections and unexpectedly missing producer outputs still fail normally.

Only mutable variables may be targets, not read-only inputs or `index`. A body output cannot target
a variable also written by `workflow.assign` in that body. Immediate
assignments to other variables remain supported, including their existing explicit ordering requirements. An explicit
`loop.exit` abandons all end-of-pass selections without reading unvisited producers, while
retaining completed immediate assignments. A failed pass never publishes partial Loop outputs;
external side effects are not rolled back. Values retain their native identity and secret labels.
TaskStream deltas remain separate under `stream_outputs` and cannot be selected as terminal updates.

### Forwarding child streams

Version `2026-10-28` adds an optional `config.stream_outputs` map. Each key is a stream port on the Loop;
its value selects a TaskStream output from a node in that body's local scope:

```json
{
  "stream_outputs": {
    "answer": {"node":"chat", "port":"delta"}
  }
}
```

Select `repeat.answer` as a public workflow output or connect it to a downstream consumer. The
[chat Loop example](../examples/chat-loop-flow.json) forwards each model request's deltas while carrying
history and usage through ordinary loop variables. Its terminal result remains the final variable state.

Forwarding is synchronous: a slow consumer applies the existing stream backpressure to the child and
pauses the current pass. Cancellation or delivery failure propagates through the normal execution path;
previously delivered prefixes remain provisional. The Loop publishes its terminal values and pass summary
once, after its body finishes. Native message domains retain independent delivery ordering: receiving
a terminal record does not replace draining pending increments. The Loop does not collect deltas to
reconstruct the terminal result.

With no stream subscriber, children retain terminal-only execution. A nested Loop can export another
Loop's stream port, with an explicit mapping at each scope boundary. Export names must be nonblank and
must not overlap loop variable names. Ordinary child outputs, unknown ports, and free-running Stream or
Event producers cannot be exported through this finite-body mechanism.

Emissions from different children remain separate packets. Ports belonging to other children are absent
from that packet; select such public outputs with `optional: true`. A single child retains its own stream
port requiredness. Existing dependency guards, loop assignments, and exit cutoffs apply before invoking
any child. Generated runners freeze the selected port contracts and reject declaration drift before execution.

## Validation

The CLI checks node IDs, edge endpoints, selected output names, reserved Loop controls, and cycles in every scope before generating runner code. The compiled runner requires a registered Loop declaration and validates ordinary kinds, configuration, ports, type compatibility, required input connections, and Loop state contracts before installation. Every failure returns a nonzero status and preserves an existing output executable.

Port connections are statically safe when the source type fits the target, such as `Int64` to `Number` or `List(Int64)` to
`Array`. A constant's configured value determines its output type, and `builtin.identity` carries known type and value
information from its data input. For example, a constant with value `42` remains `Int64` through two identity nodes.
Connecting that result to a `String` input fails compilation with both edge endpoints. A mixed constant `[1, "x"]` has
the broad type `Array`, but its known value still fails compilation when connected to `List(Int64)`; the diagnostic
identifies `/1`. Empty arrays can feed a typed list because their known value satisfies its element contract.

An unknown broad source can feed a refined target when the runtime checks the actual JSON value before invoking that
target: a plugin-declared `Any` output to `Int64`, `Number` to `Float64`, and `Array` to `List(Int64)` are examples.
Concrete conflicts such as `String` to `Int64` or `List(String)` to `List(Int64)` also fail compilation. No values are
coerced. Produced outputs are checked against their resolved types before publication, including outputs without
consumers. A runtime mismatch reports the node, port, and nested JSON Pointer path where applicable.

See [compiling workflows](compiling.md) to build and run a definition, or [node development](node-development.md) to add node kinds.

## Iteration

The [iteration example](../examples/iteration.json) runs a body graph once per input array element and returns
`{"results":[2,5,8]}`. It follows the array mapping, zero-based index, execution modes, and error policies described
by the [Dify Iteration node](https://docs.dify.ai/en/cloud/use-dify/nodes/iteration). It also accepts maps represented
as JSON objects. Add a `builtin.iteration` node to the outer graph, connect an array or object to its required
`items` input, and read the collected array from its `results` output. An empty array or object returns an empty
array after the body has passed validation. Other input shapes fail at execution before any body invocation.

```json
{
  "id": "iteration",
  "kind": "builtin.iteration",
  "config": {
    "mode": "sequential",
    "on_error": "terminate",
    "body": {
      "version": "2026-11-28",
      "dependencies": {},
      "nodes": [{ "id": "copy", "kind": "builtin.identity",
        "inputs": { "input": {"$ref": "%iteration.item"} }
      }],
      "outputs": [{ "name": "result", "node": "copy", "port": "value" }]
    }
  }
}
```

The enclosing workflow must declare `mfn-core` for both `builtin.iteration` and `builtin.identity`.
`%iteration` is an implicit body source, supplied by the compiler; do not declare a `%iteration` or
`builtin.iteration_input` node. It has outputs `item` (the current array element or map value), `key` (the map key, or JSON null for an array),
and `index` (a zero-based signed integer). Maps are visited in lexicographic key order; their `index` and collected
results use that order in both execution modes. The outer `items` input holds the complete collection.
For example, the body above maps `{"b":2,"a":1}` to `[1,2]`.
Connect `%iteration.key` to a body input to include the key in a transformation. Body
nodes, data bindings, and execution prerequisites use the body's own Flow version and ordinary graph rules.
The body exports exactly one required output named `result` through the standard `outputs` array,
selecting one terminal body port for each item; the old `body.result` field is not supported. Body node IDs belong to the body scope; outer edges cannot address them. All body nodes
are constructed and validated before the runner is installed, including when the input collection is empty.

`mode` defaults to `sequential`. `parallel` schedules up to ten item jobs through the runtime worker pool and keeps
results in input order. Actual concurrency is also capped by `RuntimeOptions.max_parallel_domains` and, for stream
instances, `execution.limits.workers`. Parallel mode is suitable when body operations are independent. Nodes in the body may be invoked repeatedly and concurrently, so a plugin with
mutable internal state must synchronize it or use sequential mode. Each invocation gets fresh context values for
`%iteration.item`, `%iteration.key`, and `%iteration.index`; body outputs from another item are never visible.

`on_error` defaults to `terminate`. With `terminate`, the first failing item stops sequential execution and fails the
iteration without publishing a partial result. Parallel execution stops scheduling new items after a failure, lets
already started items finish, and reports the lowest failed input index among those started. `continue_on_error` places
JSON null at each failed input position. `remove_failed` omits failed results while retaining successful input order.
A skipped body result counts as an item failure. `continue_on_error` exposes `List(Any)` because the array may contain
null; the other policies expose a list of the selected body's output type.

Version `2026-10-28` also allows `config.stream_outputs` to export local body TaskStream ports:

```json
{
  "mode": "parallel",
  "stream_outputs": {
    "answer": {"node": "model", "port": "delta"}
  }
}
```

Add the map alongside `mode`, `on_error`, and `body`, then select `iteration.answer` as a workflow
output or connect it to a stream consumer. Export names must be nonblank and distinct from `results`.
The body still requires an ordinary terminal `result`; incremental outputs cannot replace it.
Each export preserves its source value type and packet ownership, including sparse packets from
different children. Direct Loop/Iteration frame bodies remain synchronous; call a separate Flow
when an item needs internal stream wiring.

Sequential items forward increments synchronously. Parallel items remain concurrent and forward
increments in arrival order; terminal `results` retain input order. Values are forwarded unchanged,
so include item identity in the child's emission when consumers need to distinguish items. Parallel
forwarding uses a rendezvous and acknowledges each emission after delivery to the parent sink,
keeping backpressure bounded without buffering an item's complete stream. The borrowed sink stays
on the caller thread. Runtime worker limits still cap item concurrency, including a one-worker run.

Body failure policies continue to govern collected item results. Already delivered prefixes from a
failed item are provisional and are not retracted. Cancellation and stream delivery failure remain
fatal under every policy. Without a stream subscriber, the original terminal-only execution path
and item scheduling apply.

`config.inputs` optionally declares ordinary required inputs shared read-only by every item, for example
`"inputs":{"policy":"flow","settings":"object"}`. Supply them on the Iteration node and read them
through `%iteration.policy` and `%iteration.settings` in the body. These are arbitrary native value
types, not tool-specific captures; cloning preserves Flow identity and sensitivity without JSON
conversion. Names must be nonblank and cannot replace `item`, `key`, `items`, or `index`. Shared inputs are not
mutable Loop variables and never grant access to the parent's other outputs or arguments.

The current scope supports one iteration level. Body graphs cannot contain another Iteration node, a structured Loop construct, or access outer
context outputs directly. Pass values through the input collection or explicitly declared shared inputs, or add nodes inside the body. The runner description and
terminal UI show the Iteration node as one outer graph node. OTel emits separate item and body-node spans and logs with
the outer node ID and item index; failures remain visible even under `continue_on_error` and `remove_failed`. See
[observation contracts](observability.md#iteration-observation).

## Dependency locks

Commit the adjacent Flow lock with the definition. An unlocked build reuses compatible locked versions and updates resolution only when the current dependencies require it. `--locked` requires an existing compatible lock and never rewrites it. A cached Cargo lock is restored from the Flow lock before resolving dependencies; it is not an independent source of versions.

The lock records the runner and its validation dependencies. It does not freeze local path contents, native libraries, build-script inputs, or the Rust toolchain, and does not promise byte-identical executables.

Only one build can hold a Flow's dependency lock at a time. Contention reports a retry diagnostic. The adjacent guard file can remain after exit; the operating-system lock, not file presence, controls access. Failed compilation or validation leaves the prior Flow lock intact. Successful unlocked builds persist the lock atomically before installing the executable; installation failures report if the lock was already updated.

## Execution dependencies

`edges` is optional and never binds a target input. Output gates are available in all supported versions;
node-success prerequisites require `2026-10-19` or later:

```json
{
  "edges": [
    {"from_node": "write_file", "to_node": "notify"},
    {"from_node": "route", "from_output": "ci", "to_node": "ci_request"}
  ]
}
```

An edge without `from_output` requires successful source Task execution, including output validation and publication.
The Task may declare no outputs. An edge with `from_output` requires that output to be produced; false and null still
activate it. Omission selects node success; explicit null or an empty output name is invalid.

| Source outcome | Node-success edge | Output gate |
| --- | --- | --- |
| Successful Task with no outputs | Satisfied | No source port exists |
| Successful Task with the selected optional output skipped | Satisfied | Target skips |
| Source node skipped | Target skips | Target skips |
| Source still running | Target waits | Target waits |
| Failure or cancellation | Existing termination policy; no activation | Same |

All logical input bindings and execution prerequisites are conjunctive. Missing required gate outputs are errors, including
behind another skipped dependency. The combined graph must be acyclic; self edges, duplicate execution edges, and
unknown endpoints are rejected. Independent nodes retain existing concurrency.

Node-success edges currently connect ordinary Tasks in the same scope and input frame. This includes Tasks inside
supported bodies and Tasks processing the same Stream message. Event/Stream operators, Loop/Iteration containers,
synthetic sources, and cross-domain success edges are rejected. Operator termination and container completion are not
inferred from one message or one body step.

Context references such as `load_order.value` still require an explicit ancestor. Data bindings and execution edges
establish that ancestry; mentioning an output in a predicate or configuration template does not. Source success does not
guarantee a particular optional output exists: context reads retain their existing missing/skipped checks.

## Exclusive input bindings

Declare alternative outputs with an `exclusive` input binding:

```json
{
  "id": "consume",
  "kind": "builtin.identity",
  "inputs": {
    "input": {
      "exclusive": [
        {"$ref": "local.value"},
        {"$ref": "ci.value"}
      ]
    }
  }
}
```

At least two distinct sources are required. Every candidate participates in ordering and type checks. Compilation must
prove each candidate pair mutually exclusive, normally through different outputs of one `builtin.if_else`. Unguarded
producers, producers on one branch, and unrelated routers are rejected even if runtime values happen to select only one.
Success of a router does not prove any branch; success of a Task gated by a branch retains that necessary activation
fact. Convergence retains only facts common to every alternative.

Candidates must belong to the consumer's scope and input message domain. Resolution waits for all candidate outcomes in
the current frame: one produced value binds the input; all skipped candidates skip the consumer. False and null are
values. Unexpected absence remains an error, and failure or cancellation never selects a fallback. Runtime resolution
trusts the static proof without repeating mutual-exclusion checks.

Selection preserves shared values and secret metadata. Different input groups resolve independently; carry correlated
fields in one object when they must come from the same branch. A skipped connected optional group still skips its
consumer. Collectors retain their existing buffer and deadline behavior.

Compile the [exclusive-input example](../examples/exclusive-inputs.json) and select either branch:

```sh
mf compile examples/exclusive-inputs.json --output ./exclusive-inputs
mf run ./exclusive-inputs
mf run ./exclusive-inputs --params.ci true
```

These produce `{"result":{"mode":"local"}}` and `{"result":{"mode":"ci"}}`. Keep the branch-output gates when converging
on a shared consumer. Ordinary inputs remain jointly required.

## Migrating legacy definitions

Old connection spellings are rejected regardless of the declared version. Update each affected scope, including
inline and file-backed children, before recompiling the runner:

1. Replace `{"from":{"node":"read","port":"text"}}` with `{"$ref":"read.text"}` in the consumer's `inputs` map.
2. Move any top-level data edge into its consumer's `inputs[to_input]` as a whole-output reference.
   Keep mutually exclusive alternatives together: `{"exclusive":[{"$ref":"local.value"},{"$ref":"ci.value"}]}`.
3. Move old `control_edges` entries unchanged into `edges` and remove `control_edges`, including empty arrays.
   Do not replace a branch-output gate with node success: a router can succeed while skipping that branch.

Changing the version alone is not a migration. Provider configuration and selected workflow outputs do not change.

## Optional workflow results

A selection such as `{"name":"result","node":"branch","port":"value","optional":true}` omits its key when the source port or node is explicitly skipped. A produced null remains `"result": null`. Missing outputs without a skip marker remain errors. Output selections are required by default, so selecting a skipped required output fails with its name and source ID. All omitted selections produce `{}`.

The optional field requires updated support packages. Existing `2026-09-26` definitions retain strict defaults; default-false selections are omitted when serialized. Old runtimes reject new fields rather than silently changing behavior.

## If, else-if, and else

The [single-condition example](../examples/if-else.json) returns `{"accepted":{"amount":150}}`. The [else-if example](../examples/else-if.json) returns `{"medium":{"amount":500}}`. Both use `audit` to trigger routing while conditions read the earlier `load_order.value` output from context. Incoming dependencies determine activation; condition references do not add dependencies.

Configure one or more ordered branches:

```json
{
  "branches": [
    {
      "id": "large",
      "condition": {
        "source": { "output": "load_order.value", "path": "/amount" },
        "operator": "gte",
        "value": 1000
      }
    },
    {
      "id": "medium",
      "condition": {
        "source": { "output": "load_order.value", "path": "/amount" },
        "operator": "gte",
        "value": 100
      }
    }
  ]
}
```

The first matching branch produces true; all other outputs are explicitly skipped. If no condition matches, `else` produces true. Later predicates are not evaluated after a match, but every predicate's syntax and output reference is validated during compilation. Branch IDs match `[A-Za-z_][A-Za-z0-9_-]*`, must be unique, and cannot be `else`. Changing array order changes precedence without changing port names.

`source.output` is an exact `${node_id}.${output_name}` context key. `source.path` is a JSON Pointer within that value: empty selects the root, `/items/0/price` selects a nested value, and `~0` / `~1` encode `~` / `/` in keys. Business values remain in context; router outputs are activation signals. Downstream nodes can bind the original data separately from their control dependencies.

| Operators | Literal | Behavior |
| --- | --- | --- |
| `eq`, `ne` | Required scalar `value` | Typed equality; strings are case-sensitive, numeric forms compare numerically |
| `gt`, `gte`, `lt`, `lte` | Required numeric `value` | Numeric ordering without rounding 64-bit integers through floating-point conversion |
| `exists`, `not_exists` | No `value` field | Test field or output availability |

No implicit conversion occurs. A present null exists and can be compared with an explicit null literal. Missing fields or explicitly skipped outputs are unavailable to existence checks; comparing them is an execution error. Unexpectedly omitted outputs and pending producers are errors even for existence checks. Objects and arrays cannot be compared in this version. Reached condition errors include the branch, qualified source, path, and operator.

A selected output can fan out to multiple downstream nodes; all eligible consumers execute. Only one branch output is active per router invocation. A node gated by mutually exclusive outputs is skipped rather than acting as a merge. Compound boolean expressions and field-to-field comparisons are deferred.

Construction validates nodes, dependencies, message ownership, and execution-domain plans before returning an
executable Flow. `FlowRuntime` consumes prepared plans; it does not construct nodes or return graph construction
errors. Generated projects resolve linked providers in their Cargo build script and emit constant dependency,
execution-domain, and message-ownership tables. `prepare_workflow` binds fresh executors to those tables; launch
does not rebuild or repartition the graph. Loop and Iteration bodies use the same compiled layouts. Runtime
input validation, worker startup, and node execution can still fail after construction succeeds.

The runtime groups task nodes into synchronous execution domains. A linear chain stays in one domain and runs in
topological order. Forks split into separate branch domains, which can run concurrently when ready; a join waits
for every predecessor domain. Concurrency is bounded by `RuntimeOptions.max_parallel_domains`, which defaults to
four. Independent domains may complete side effects in either order, while dependencies and selected output order
remain stable. In stream workflows, execution domains are distinct from message domains, which continue to define
message identity and FIFO ordering. Domains inside Loop and Iteration scopes run serially in topological order to
preserve scope writes and exit behavior; Iteration can still process separate items in parallel through the same
bounded worker pool.

Each domain forks an immutable execution-context snapshot and records its writes separately.
The compiler fixes which inherited output keys are visible, including the message source for
stream domains. Forking shares state without copying the visible output map; completed sibling
branches cannot become visible merely because they finish earlier. Successful domains commit
their declared outputs while scope writes retain the existing Loop ordering. Execution snapshots
are independent of optional observation snapshots and do not retain execution history.

## Workflow startup parameters

Schemas `2026-10-03` and `2026-10-19` promote the inputs of top-level initial nodes to workflow parameters. An initial node
has no incoming data or execution dependencies. Its configured input types and required flags define the interface;
the workflow does not repeat those declarations. A node behind a control edge still needs its required
data connections. Loop and Iteration body inputs stay local to their enclosing scope.

The startup interface uses flat qualified arguments: version `2026-10-11` for ordinary
inputs, or `2026-10-16` when [parameter bindings](#parameters) are present. Recompile runners with an older
interface before launching them through the updated CLI. Definition versions `2026-10-03` and `2026-10-19` share this startup-interface contract.

Pass parameters directly as `--node.port VALUE` or `--node.port=VALUE`:

```sh
./workflow --read.path /data/events.jsonl --copy.input '{"count":42}'
```

String ports accept plain text. Numeric, boolean, null, array, and object ports accept JSON values;
nullable string ports also accept `null`. Use `=` when a string starts with `--`. Repeated parameters,
unknown names, and missing values are rejected. Qualified names are matched as complete keys, including
dots within node IDs or port names. Ambiguous qualified names fail during workflow preparation.

The in-memory API, `--inputs`, and `--inputs-file` use a flat JSON object with the same qualified names.
Named parameters cannot be combined with either JSON transport option. Named transport and the canonical
JSON forwarded to the runner must each fit within 1 MiB:

```json
{
  "read.path": "/data/events.jsonl",
  "copy.input": { "count": 42 }
}
```

All startup arguments are checked before any node executes. Unknown parameters, missing required values,
duplicate JSON keys, and type mismatches fail with input context. Optional omissions stay absent; explicit
null is checked against the port type. Parameter values do not specialize the compiled graph or persist
between invocations. `describe_workflow_inputs` inspects configured requirements without executing nodes;
`execute_compiled_with_inputs` and `Flow::execute_with_inputs` bind values through the same validator.

Older single-run schemas keep their required-edge rules.

## Combined terminal and incremental results

A combined provider declares terminal and incremental ports separately and executes once. Use ordinary
port references for both categories:

```json
{
  "outputs": [
    {"name": "increments", "node": "group.count", "port": "delta"},
    {"name": "total", "node": "group.count", "port": "total"}
  ]
}
```

This fragment assumes a combined provider named `group.count`, such as the counting provider in
[node development](node-development.md#combined-task-and-stream-execution). Node IDs remain opaque;
dots are not path separators. Incremental graph edges and output selections select streaming execution
automatically during compilation. A combined node with only terminal consumers keeps finite execution.
Finite scopes and isolated Task targets retain terminal-only adaptation without an unread receiver.

A combined node's terminal ports stay in its input domain; its incremental ports create a separate ordered
domain. One consumer cannot implicitly correlate values from different domains. A workflow may select
outputs from multiple domains, but each JSONL record contains only the fields selected in its own domain.
Per-domain ordering and native delivery acknowledgment remain enforced. Successful workflow completion
waits for connected work to drain, and terminal values are never reconstructed from increments.

The chat conversation Flow uses a Call with an incremental preview port alongside terminal ports.
Host-managed title generation, settlement compaction, and persistence depend on the terminal values, not preview delivery.

## Streaming through the in-memory API

Schemas `2026-10-03`, `2026-10-19`, and `2026-10-23` infer streams from Event/Stream node contracts
and consumed or selected incremental ports. `execution` accepts optional `limits` without a mode field;
its presence does not force a terminal-only graph into streaming execution. Initial
nodes receive their workflow parameters once. Initial tasks and their ordinary dependencies execute in one
startup frame; producers execute independently and emit messages into their own domains. An empty graph or a
task-only graph finishes without external input. A producer reached through startup tasks also starts once.

Use `builtin.readline` to read UTF-8 text lines from a file or stdin. Its optional string input `path`
selects a regular text file when supplied, including through a symbolic link to a regular file. FIFO paths,
directories, devices, and sockets are unsupported and cause execution to fail. A FIFO path is rejected
without waiting for a writer. Omission selects `TextInput` supplied by an embedding host;
compiled runners require a path because they do not supply business stdin.
Its string output `line` preserves blank lines and whitespace and strips LF/CRLF delimiters. JSON parsing
belongs in downstream nodes. Other StreamNodes can
obtain data from files or services using their startup parameters. Every source is an ordinary declared node;
there is no injected node or global input type. Initial event nodes require an upstream activation source.

Task branches can rejoin within one message domain. Event and producer emissions create new domains. Joining
an earlier item with a collected output, broadcasting startup values into emitted frames, or joining
independent sources requires an explicit correlation operation, which is currently unsupported. Context
references and selected outputs respect the same boundary. Synchronous bodies still contain only tasks.

Producers close by returning. Each source drains
independently; workflow completion waits for every source, downstream work, and selected output delivery.
See [the instance API](node-development.md#in-memory-streaming-instances) and
[runner instructions](compiling.md#streaming-runners).

### Batch collection

Link `mfn-core` and insert `builtin.batch` into a streaming graph. Its required configuration fields
are positive `max_items` and `max_wait_ms`. Connect an upstream value to `item`; `items` emits the entire
ordered array, with inferred type `List(T)` for input type `T`.

The first item starts the timeout. Later items do not extend it. Reaching the count threshold emits a
full batch; timeout or upstream close emits a nonempty partial batch. An item arriving at the deadline
belongs to a new batch. Empty buffers emit nothing. A skipped input adds no item, while existing
buffered items retain their deadline. Arrays and null remain individual elements.

Downstream nodes receive one invocation per emitted batch. Input and batch values belong to different
message domains. Failure discards a partial buffer without flushing or retrying.

Batch runs through the in-memory API and standalone runners, and is rejected inside synchronous
Loop/Iteration bodies. Its state is independent for every workflow instance.
The [streaming Batch example](../examples/stream-batch.json) demonstrates the standalone input and output contract.
