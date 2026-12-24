# Workflow observation contracts

## Availability and package boundaries

`mf-telemetry` provides versioned descriptions, lifecycle events, workflow/run identities, sequence reservation, validation, and mapping into OpenTelemetry log records. Shared runtime instrumentation and generated execution accept caller-owned observations. Compiled runners embed the facts needed to derive graph and interface views and initialize OTel export only when an endpoint is configured.

`mf-tui` contains the local OTLP receiver, state reducer, graph renderer, and CLI-only process supervisor used by `mf run <executable> --tui`.

`mf-runtime` depends on the minimal telemetry package. `mf-cli` depends on the separate `mf-tui` package for bounded description preflight and local reception. Neither the compiler nor runtime depends on `mf-tui`. Generated runners enable OTLP export support by default, while `mf compile --no-telemetry` omits the SDK and HTTP client. Neither runner includes terminal dependencies or `mf-compiler` in its normal dependency closure. The compiler remains a build dependency only.

The `mf-telemetry/otlp` feature selects the OTel SDK and OTLP/HTTP protobuf exporters with an explicit blocking HTTP client and TLS support. Enabling the feature alone does not initialize an exporter. The generated runner owns provider initialization and bounded shutdown; libraries do not install global providers for callers.

```sh
nix develop --command cargo check -p mf-telemetry --no-default-features
nix develop --command cargo test -p mf-telemetry --all-features
nix develop --command cargo test -p mf-compiler --test telemetry_boundary
```

## Observing execution with caller-owned providers

`Observer::new(&traces, &logs)` obtains workflow instruments from application-owned OTel providers without installing globals. `CompiledWorkflow::start_observation(&observer, run_id)` computes the canonical workflow identity, creates one run scope, and emits `mf.workflow.started`. Keep the providers alive for the entire run and flush/shut them down in the application after either success or handled failure.

Use `execute_compiled(&plan, &registry, Some(observation))` to cover node construction, dependency resolution, invocation, publication, and output selection in memory. `Flow::execute_with_observation(Some(observation))` covers execution of nodes that have already been constructed; it cannot report construction that happened before the run. Use `Flow::execute()` when observation is not needed.

Source from `CompiledWorkflow::generate_artifacts(&registry, options)` provides
`prepare_workflow(registry, observation)` to bind a fixed layout. Binding errors use
`mf_runtime::generated::BindError`; execution errors use `WorkflowRunError`. Execute with `FlowRuntime`
and the ordinary input, observation, and context APIs. Initialize the registry inside
`ExecutionContext::run` to observe preparation and execution in one scope. An early error before a
node is identified becomes a workflow preparation failure.

`CodegenOptions::default()` enables eligible typed segments for standalone runners. Set
`preserve_intermediate_outputs` for hosts that inspect intermediate values through execution contexts.
Streaming workflows expose `prepare_stream`. Both modes use the same fixed binding backend and do
not compile graphs at startup.

The runnable example uses in-memory SDK exporters and performs no network export:

```sh
nix develop --command cargo run -p mf-compiler --example observe
```

Expected output:

```text
mf.workflow.started
mf.node.started
mf.node.finished
mf.workflow.finished
spans: 2
{"answer":42}
```

See `crates/mf-compiler/examples/observe.rs` for provider ownership and cleanup. The example's SDK dependencies are development dependencies and do not enter standalone runner dependency graphs.

### Spans, events, and failure boundaries

A workflow span covers its run scope. Each executed or failed node gets a unified `mf.node` span under its active
parent span (`mf.workflow`, `mf.loop.pass`, `mf.iteration.item`, or `mf.call`), including dependency
failures. Conditionally skipped nodes do not create `mf.node` spans; their `mf.node.skipped` records inherit the
active parent span context without setting error status. Each Loop pass has an `mf.loop.pass` span under its Loop-node span; each
Iteration item has an `mf.iteration.item` span under its Iteration-node span; each Flow or Router call has
an `mf.call` span under its caller-node span. Nested containers repeat this parent-span chain.
`mf.node.started` is emitted immediately before invoking the implementation;
node success is emitted only after output validation/publication. Construction failure can emit a failed node record
without a start. Root output-selection failure
leaves successful node outcomes intact.

Lifecycle LogRecords go directly to the dedicated OTel logger, independently of span sampling and diagnostic
`event_enabled` checks. They can arrive while node spans remain open. Use an unfiltered lifecycle processor pipeline;
caller-supplied processors/exporters can still discard data, and those losses remain visible through sequence gaps or a
missing final boundary. Use background batch processors for network export because instrumentation invokes the
configured OTel processors synchronously. Custom processors must be nonblocking and must not panic.

The run context is active during preparation/execution and a node context is active during each shared step. A plugin using a caller-provided OTel tracer can start a child span with the ordinary current-context API inside `TaskNode::execute`. The library does not choose plugin tracers or propagate context into plugin-created threads; plugins must explicitly attach a captured context there. Context guards restore the prior caller context on return or unwind.

No library call shuts down the application's providers. Panic/unwind preserves the original panic and ends held spans without fabricating a workflow finish or successful node outcome. An abandoned scope therefore has no terminal boundary. Handled errors retain the original execution result; dropped or unencodable telemetry never becomes a workflow error.
OTel lifecycle events contain execution metadata. Optional input/output history uses the snapshot events described below;
it does not enable workflow replay or retry scheduling.

## Workflow and run identity

A workflow identity is `sha256:` followed by 64 lowercase hex digits. Hash compact UTF-8 JSON of an object containing
`definition`, `execution_order`, and `identity_version: 1`. Recursively sort object keys and preserve array order. Use
serde_json's number and string encoding without a trailing newline. For example, integer `1` and floating-point `1.0`
retain different encodings. The input is the serialized compiled definition, including configuration and defaults,
rather than the raw source file's spelling. It does not identify plugin binary contents.

`WorkflowId::from_definition` implements this contract. Golden input and an independently computed SHA-256 digest live in `crates/mf-telemetry/tests/fixtures/identity-*`. Format changes require a new identity format version. A hash of low-entropy configuration is not a confidentiality boundary.

Each invocation has a fresh canonical lowercase UUID v4 `RunId`, independent of trace identity. For the original flat protocol, a node has one lifecycle per `(run_id, node_id)`. In Loop-capable runs, each actual invocation is identified by `(run_id, loop_path, local_node_id)`; repeated passes are not retries. There is no workflow retry policy. Definition IDs and port names are opaque strings and are never split on punctuation.

## Description schema

Description version `2026-09-27` contains `workflow_id`, `nodes`, `data_edges`, `control_edges`, and
`execution_order`. Version `2026-09-29` adds `loop_bodies`: each entry has a static path of
enclosing Loop IDs and a local graph with the same node and edge metadata. The synthetic `%loop`
source appears in its body graph. Nodes contain `id` and `kind`; edge endpoints carry connected port
names. The graph record excludes Loop configuration, variable values, predicates, and ordinary node
configuration. The graph does not include the full effective port table. Compile validation checks
those contracts by constructing plugin instances.

Version `2026-10-03` adds `execution` metadata with the execution mode and lifecycle schema, and requires
interface inspection. The manifest interface record exposes initial-node input types,
required flags, and runtime resource declarations. Inspection reads the embedded manifest without constructing providers.

Description version `2026-10-19` adds `order_edges` to root and body graphs. Each entry contains only `from_node` and
`to_node`, identifying a Task-success prerequisite. These edges participate in identity, ordering, initial-node
interface validation, and skip-cause validation. Output gates remain in the inspection model's `control_edges`; these
inspection fields are distinct from the authoring format. A node-local `$ref` appears in `data_edges`, with
`exclusive: true` for each candidate of an exclusive input. A configuration `$ref` alone creates no edge.

Earlier supported descriptions use finite event schema `7` or streaming schema `8`. Description
`2026-11-09` adds definition-origin-aware Flow scopes and uses finite schema `9` or streaming schema `10`.
Description `2026-11-11` adds each cluster's optional `collapsed` default while retaining those event schemas.
It changes only the initial TUI layout; later folding remains session-local, and PiPs still expose running members.
Old readers reject unsupported event versions before execution. Node-success skip causes use `{"node_success":"source"}` without a fabricated
port; output skip causes keep their existing source-node/source-output fields.

The new description also includes static Iteration bodies when needed to describe success dependencies.
`WorkflowDescription::body` looks up any described body; `loop_body` accepts Loop and Call lifecycle paths. Iteration
item execution remains separate span/detail observation and cannot masquerade as a Loop pass.

New runners name the synthetic Loop source `%loop`. Description readers also accept `$loop` from
previously compiled runners, preserving its original node IDs and workflow identity.

`WorkflowDescription::from_json` rejects unsupported versions, oversized input (16 MiB), duplicate IDs, incomplete
execution order, missing endpoints, empty edge port names, backward edges, and duplicate input/control bindings.
`to_json` validates before encoding. Public structs can be assembled by callers; validate them before use. Additive
unknown fields are accepted within the current version and omitted when re-encoded. No description field carries node
configuration, predicate values, or business inputs/outputs.

Graph-relative event validation checks workflow/node identity, position, sequence bounds, and skip causes against known edges. It checks reported produced/skipped port names for nonempty uniqueness, but cannot prove that they enumerate every output or match unconnected dynamic ports. The runtime validates its own effective ports before emitting events; the TUI keeps unavailable port metadata distinct from a missing lifecycle record.

## Embedded manifest format

Manifest payload version `2026-11-28` separates original definition resources from a public inspection projection.
`definition` retains the root declaration; `entry` and `sources` identify the captured UTF-8 definition resources.
The `descriptor` contains the validated observation `description` and prepared `input_schema`, including workflow identity,
actual execution mode, child observation scopes, provider-declared types, bindings, and conditional stdin ownership.
`node_targets` exposes isolated task interfaces and observation identities without compiled node indices.
Compiler IR, graph relationships, scheduling layouts, and typed optimization evidence are not persisted.
`description()`, `interface()`, and `workflow_id()` read this projection without planning or preparing providers;
`node_definition(id)` borrows a root declaration by exact ID. The same build preparation supplies execution and inspection.
The definition contains full static configuration, including private literals, parameter defaults, and dependencies.
Configuration expressions remain unresolved; invocation values and environment-derived values are not materialized.
Execution descriptions store the mode; `event_schema_version()` derives the event protocol without a duplicate field.
Declared callbacks and explicitly granted runner I/O may share a local RPC socket; OTLP remains independent. Without an output grant business results stay on stdout. Older manifest versions require recompilation. Invalid orders,
inconsistent input contracts, missing required facts, and unexpected properties fail validation.
The combined UTF-8 JSON payload remains limited to 16 MiB.
New Linux and macOS runners embed these bytes in `.mf_manifest` (ELF) or `__DATA,__mf_manifest` (Mach-O), respectively.
The section is retained through release optimization, LTO, and supported stripping, including telemetry-disabled builds.
Manifest inspection reads the frozen records without preparing providers or launching the runner.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 bytes | Magic `MFMANIF\0` |
| 8 | 4 bytes | Unsigned little-endian framing version, currently `1` |
| 12 | 8 bytes | Unsigned little-endian JSON payload length |
| 20 | Declared length | One complete JSON manifest |

Readers reject duplicate JSON members, unsupported versions, truncated or oversized records, invalid graph/interface
contracts, and trailing data other than at most 4 KiB of zero alignment padding. These bytes are a portable serialization,
not a Rust object layout. The existing workflow ID identifies the compiled definition rather than authenticating plugin code.

## Lifecycle fields

Use the instrumentation scope `mf.workflow`. Event names, timestamps, and optional trace/span context use native OTel fields. `WireRecord` is a transport-independent logical view of these fields for fixtures and adapters; its JSON representation is not an OTLP/HTTP request envelope.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `mf.schema.version` | Signed integer | Event schema: 7/8 for earlier finite/stream lifecycles; 9/10 for Flow-origin-aware finite/stream lifecycles |
| `mf.workflow.id` | String | Identity shared with the description |
| `mf.run.id` | String | Identity of this invocation |
| `mf.event.sequence` | Signed integer | Positive per-run sequence starting at 1 |
| `mf.node.id`, `mf.node.kind` | Strings | Required on node events |
| `mf.outcome` | String | `succeeded`, `failed`, or `skipped` on terminal records |
| `mf.failure.phase` | String | Failure phase when failure context is present |

The body is an OTel structured map, not a JSON message string. All counts and monotonic nanosecond offsets use nonnegative signed 64-bit integers. Optional fields are omitted in emitted records. Native event timestamps use Unix nanoseconds; trace IDs and span IDs must be canonical, nonzero IDs when supplied. Trace flags can describe an unsampled span; lifecycle delivery must remain independent of span sampling.

| Event | Body and boundary |
| --- | --- |
| `mf.workflow.started` | `elapsed_ns: 0`; sequence 1, before preparation |
| `mf.node.started` | `position`, `elapsed_ns`; dependencies resolved, implementation about to run |
| `mf.node.finished` | `position`, `elapsed_ns`, available `duration_ns`, `produced_ports`, `skipped_ports`, optional `failure` map; Loop success also carries `loop_summary` with pass count and stop reason |
| `mf.node.skipped` | `position`, `elapsed_ns`, `causes` with `source_node`/`source_output`, and all skipped output names; no invocation |
| `mf.loop.pass.started` | Loop path and `elapsed_ns`; before each body traversal |
| `mf.loop.pass.finished` | Loop path, `elapsed_ns`, and `completed`, `exit`, or `failed` outcome |
| `mf.workflow.finished` | `elapsed_ns`, optional `failure_node_id` and `failure`; outcome is a native attribute |

`failure` contains a diagnostic `message`; its phase is the `mf.failure.phase` attribute. Phases are `preparation`, `dependency`, `execution`, `publication`, and `output_selection`. Pre-invocation failures have no execution duration. Failed nodes have no published port outcomes. A failed workflow requires failure context; successful outcomes cannot carry it.

Lifecycle bodies contain execution facts and outcomes. Sequence identity belongs to the transport
envelope; the terminal record's own sequence closes that envelope. Nodes without received outcomes
remain Unknown after a workflow or pass finishes. Schemas 1 through 6 are retired; existing runners
must be rebuilt to emit the current protocol.

This logical fixture demonstrates successful node completion:

```json
{
  "scope": "mf.workflow",
  "event_name": "mf.node.finished",
  "time_unix_nano": 1700000000000000000,
  "attributes": {
    "mf.schema.version": 7,
    "mf.workflow.id": "sha256:67389167c589949c07cb3864dbb0bcca61d38bfaef42649c24042cc35875e2a9",
    "mf.run.id": "12345678-1234-4234-9234-123456789abc",
    "mf.event.sequence": 3,
    "mf.node.id": "load.order",
    "mf.node.kind": "fixture.source",
    "mf.outcome": "succeeded"
  },
  "body": {
    "position": 0,
    "elapsed_ns": 20,
    "duration_ns": 10,
    "produced_ports": [
      "value.part"
    ],
    "skipped_ports": []
  }
}
```

`WireRecord::decode` checks required fields and local event invariants. `LifecycleEvent::validate_for` additionally checks graph identity, positions, kinds, ports, and skip dependencies. Run identity matching and cross-record state reduction belong to the later receiver. `WireRecord::write_to` fills a fresh OTel record created by a caller-owned logger; it neither emits that record nor manages the provider.

## Model request observations

The `mf.observation` log scope carries `llm.request.started`, `llm.response.first_output`, and
`llm.request.finished`. Each structured body identifies its `call_id`; request boundaries carry the model,
node/scope attribution, and available call facts. Source timestamps and native trace/span correlation are retained
unchanged by local collectors and OTel export. The first-output observation is emitted before downstream publication
of the first nonempty text or tool-call delta. These observations do not consume workflow lifecycle sequence numbers
or change lifecycle schema versions.

Application hosts derive request duration and first-output latency from corresponding event timestamps, then combine
those windows with provider output-token counts. `mf_telemetry::events::collect` installs a local collector in
the observation Context; `events::record` shares each source event with that collector and the active exporter.
Existing observation contexts propagate collection across worker and nested invocations. Runtime execution
contexts do not store event recorders. Executable receivers consume the same observations from OTLP. Missing or inconsistent observations yield
unknown timing rather than fallback receiver-time measurements. Diagnostic log retention does not gate aggregation.

## Sequences and acceptable loss

Reserve sequences before serialization/enqueueing through `mf-telemetry::transport::EventSequence`.
A dropped record consumes its sequence. The final reservation closes the sequence permanently, and
retransmitting a record preserves its identity. The signed 64-bit sequence space is independent of
node counts and Loop sizes. Exhaustion never wraps or fabricates a terminal
boundary.

`mf-telemetry::transport::DeliveryTracker` owns delivery evidence for both finite and streaming
lifecycle transports. It uses the reserved sequence, a payload witness, and the terminal marker to
track gaps, reordered deliveries, duplicates, conflicting retransmissions, and the verified contiguous
prefix. It has no knowledge of nodes, Loop passes, or execution outcomes. Its witness window and
reported gap ranges are bounded independently; exhausting the reorder window retains an explicit
verification failure. A terminal marker cannot truncate an already observed suffix.

The tracker also owns collection closure, local rejection counts, and the resulting `Completeness`
state. The TUI exposes its `DeliverySnapshot` directly as `LifecycleIntegrity`. Node and Loop protocol
conflicts, observation errors, and display-retention overflows are reported separately through
`StateSnapshot.observation`; they do not change transport completeness. Execution counters and node
states remain business facts for rendering and validation. A producer that never emits a business
event leaves no transport evidence for that event.

Observation loss is acceptable. Consumers must expose gaps and local drops, and must not claim completeness without evidence:

- While active, collect events and show any pending gaps; late arrival can close a gap.
- After bounded draining, a valid final record and every received sequence through it can establish lifecycle completeness.
- Remaining gaps or local lifecycle drops mean incomplete observation.
- A missing final record means an unverified tail and unknown total loss, including when no telemetry arrived at all.
- A wholly lost suffix during a long-running node cannot be detected immediately without later evidence. Keep completeness unconfirmed.

There is no replay, persistent journal, reconnect protocol, node rescheduling, or full-state recovery. Known missing sequences and local drop counts can overlap; do not sum them as distinct losses. Trace availability and diagnostic-history truncation are separate from lifecycle completeness. Missing telemetry must not alter workflow results. Missing business stdout is a separate CLI output error.

### Loop invocation identity and pass boundaries

Node records include a `loop_path` list in the structured body. Each entry has an opaque
Loop node ID and a zero-based pass index. Top-level nodes have an empty path. The event's local node
ID, kind, and position resolve against the body graph named by that path. Nested paths keep scopes
distinct even when bodies reuse node IDs. `mf.loop.pass.started` and `mf.loop.pass.finished` carry
the full path. A pass finish records whether the pass completed, exited, or failed. A successful Loop node finish carries `loop_summary` with the number of passes and a stop
reason of `condition`, `maximum`, or `exit`. No record carries loop variable values or node
configuration.

Pass and workflow boundaries preserve their declared outcomes. A known missing body outcome stays
unknown after later passes complete; its delayed record can close a transport gap. Loop summaries
retain the actual pass count and stop reason for display, independently of delivery verification.

Each entered pass creates an `mf.loop.pass` span under the corresponding `mf.node` Loop invocation (both
at top level and inside Iteration items). Its local `mf.loop.id` and `mf.loop.index` attributes identify
the pass without duplicating ancestor call paths; `mf.loop.outcome` records `completed`, `exit`, or
`failed` at the end. A failed pass sets an error span status. The start and finish LogRecords carry the
pass span's native context, while body-node spans and their captured input/output snapshots inherit its
context. Nested Loops, Iterations, and Calls (`mf.call`) therefore preserve their ancestry strictly through
the parent span chain without placing variable values or node configuration in span attributes. Sampling or
export can omit spans without suppressing lifecycle LogRecords.

## Iteration observation

An Iteration remains one node in its containing workflow lifecycle stream. New descriptions can additionally expose its
static body graph. Its ordinary
`mf.node` span and `mf.node.started` / `mf.node.finished` records bracket the complete array operation. Repeated body
invocations use a separate `mf.iteration` instrumentation scope so they do not consume the bounded outer lifecycle
sequence or appear as duplicate node outcomes in the terminal UI.

Each started item emits `mf.iteration.item.started` and `mf.iteration.item.finished` logs and an `mf.iteration.item`
span. Each executed or failed user-defined body node emits `mf.iteration.node.started` and
`mf.iteration.node.finished` logs with a unified `mf.node` span parented to the active `mf.iteration.item`,
`mf.loop.pass`, or `mf.call` span; conditionally skipped body nodes emit `mf.iteration.node.skipped` under that active
parent span without creating an `mf.node` span. Dependency failures can finish a node without a start record. All detail logs carry
`mf.workflow.id`, `mf.run.id`, `mf.iteration.id`, and zero-based `mf.iteration.index`; body-node records also carry
`mf.node.id` and `mf.node.kind`. Terminal records include an outcome, duration when available, and failure context.
They exclude item and result values. Plugin-provided failure messages can contain data supplied by that plugin.

New runners also emit an `mf.iteration.finished` invocation boundary. Each detail log includes
a JSON `mf.iteration.context` attribute with an invocation ID, static Iteration and body paths, the owning Loop/Call
path and streaming invocation when present, item index, independent detail sequence, and elapsed time from run start.
The invocation ID separates repeated executions of the same Iteration; body paths distinguish nested Calls with
same-named nodes. The invocation boundary uses index zero without asserting that an item exists. Detail delivery gaps,
conflicts, and retention limits are reported separately from outer lifecycle integrity. Flow-origin-aware
item details use schema `2` in `mf.iteration.context.v2`, separating the runtime scope frames from the
actual definition path. This preserves item correlation when a received Flow is defined elsewhere.
The initial dynamic-item support rejects targets containing nested Loop/Iteration scopes before target
effects; ordinary bodies and nested static Calls remain supported.

When an Iteration runs inside a Loop body, item detail spans inherit that pass's Iteration invocation span. The item
span is a child of the Iteration node span, and each body-node span is a child of its item span. The
item context is attached in its worker thread, so spans created by a body plugin during its node invocation inherit
that body-node context. Parallel completion order can differ from input order; use the item index and trace parentage
to group records. Under `continue_on_error` or `remove_failed`, failed items and body nodes retain failed detail
outcomes while the outer Iteration node can succeed.

The terminal UI reduces correlated detail logs into live per-item body states, including nested Calls, without waiting
for completed spans or requiring trace sampling. Raw log retention limits do not stop state reduction. Live node events
focus the corresponding visible node, and parallel item executions have separate picture-in-picture views even when
they run the same body node. Expand or collapse a described body inline, and use `[` / `]` to browse retained items.
Manually selected older items stay selected while new records arrive. Item history, invocation history, node state,
and delivery witnesses are bounded; completed history is retired before active work. Unobserved outcomes remain unknown,
and unresolved running nodes become unknown when an invocation ends or interrupted when observation closes. Outer
Iteration success never supplies missing item outcomes. Legacy logs without correlation metadata remain available in
session logs, while the body graph reports that no item records are retained. Item spans remain independent of Loop
lifecycle records.

## Runner export configuration

The generated runner initializes exporters only in execution mode when `OTEL_EXPORTER_OTLP_ENDPOINT`,
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, or `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` is set to a nonempty URL. Signal-specific
endpoints override the generic URL; a missing signal endpoint without a generic URL leaves that signal local.
`OTEL_EXPORTER_OTLP_HEADERS` and signal-specific headers are interpreted by the official exporter. HTTP protobuf is
selected explicitly. When configured, both providers share a blocking TLS-capable HTTP client and use bounded background
processors. Their shutdown attempts to export remaining records within a finite deadline even when execution fails.

Build validation and direct manifest inspection do not initialize execution export or execute workflow nodes.
The CLI reads graph and interface metadata directly from the executable with bounded file reads.

## Local reception and state aggregation

`mf-tui::receiver::LoopbackReceiver::bind` opens an ephemeral `127.0.0.1` OTLP/HTTP endpoint for one described workflow
and run ID. It accepts protobuf logs at `/v1/logs` and spans at `/v1/traces`. Request bodies are limited to 8 MiB,
each signal request to 1,024 records, and active connections to 16. A request has a two-second read deadline. An HTTP
success response follows decoding, session checks, and state admission; it does not claim that later network hops or
the TUI display are complete. Unrelated runs are ignored. Malformed matching lifecycle records and receiver errors
remain visible as local drops or observation errors. Once a valid frame is admitted, graph and business
validation errors preserve its delivery evidence and enter the separate observation diagnostics.
Trace-only drops do not invalidate lifecycle completeness.

For finite runs, `mf-tui::state::SessionState` keeps one state record per outer node, sparse per-invocation scope state, and independently bounded transport evidence. It retains details for up to 64 recent pass frames and aggregate counts when older pass details leave the view. Identical retransmissions are ignored; conflicting sequence content or
incompatible terminal outcomes are surfaced without moving a terminal node back to Running. A finish event can arrive
before its start, and later evidence may close an active sequence gap. Nodes without observed outcomes remain Unknown after the terminal boundary.

Session admission limits the total described nodes across all scopes to 10,000 and individual lifecycle events to 128 KiB. State snapshots retain
at most 64 missing ranges and 64 diagnostic entries, each at most 1 KiB; omitted ranges and diagnostic bytes are counted.
Each node retains at most 32 produced and 32 skipped port names of 128 bytes each, 32 short skip causes, and 4 KiB of
failure text. Omitted display metadata is counted separately from lifecycle loss. The receiver rejects records that
exceed admission limits rather than allocating memory proportional to untrusted decoded content indefinitely.

Completeness stays Collecting while transport evidence is unresolved and late records may still arrive.
A final record with every sequence received and no local lifecycle drops, conflicting transport
identities, or exhausted transport evidence is Complete. Remaining transport gaps or rejections after
bounded collection are Incomplete. Business outcomes may remain Unknown even when transport is
Complete; protocol diagnostics remain visible independently. If the final record is absent, the tail is UnverifiedTail and its total
missing count is unknown, even when no telemetry arrived. Known missing ranges and local drop counts may overlap and
must be shown separately. Observed span count, trace drops, and diagnostic truncation are separate indicators; none
proves lifecycle loss. There is no replay, persistence, reconnect, retry scheduling, or workflow restart.

## Input and output history

Generated runners collect value history only when `MF_CAPTURE_SNAPSHOTS=1` and an OTLP logs
endpoint are configured. TUI execution sets this flag in either mode and uses its existing loopback `/v1/logs`
endpoint. Ordinary execution does not allocate a snapshot recorder. Runners built with
`--no-telemetry` report that data history requires a telemetry-enabled build.

Both finite and streaming execution attach the same `mf_runtime::SnapshotRecorder`
notification handle. It publishes node scope, outcome, and redacted inputs/outputs;
it retains no history, value dictionary, or encoding state. `SnapshotEvent` values
are independent observation boundaries. Runtime execution snapshots used for
branch isolation and output routing are separate from this observation history.

The observation publisher (`mf_telemetry::capture::SnapshotPublisher`) owns only
sink lifecycle and typed capture diagnostics. Each node record contains its actual
inputs and outputs, keyed by port name. It needs no `ValueId`, deduplication cache,
LRU policy, or historical roots. Payloads are released after publication.

Snapshot events use the `mf.snapshot` instrumentation scope and the standard OTLP
`LogRecord` body. Each packet includes `mf.workflow.id`, `mf.run.id`,
`mf.snapshot.version` (currently 2), `mf.snapshot.sequence` (starting at zero),
and a SHA-256 `mf.snapshot.digest` byte array. The digest uses the canonical
typed-body encoding implemented by `mf-telemetry::snapshot`; map key order is ignored.
`mf.snapshot.record` carries a structured map containing a version-2 header,
a self-contained node snapshot, or an end marker. There are no value-definition
records or references to earlier payloads. Signed integers and floats use native
OTLP values, preserving integer/float distinctions and negative zero. Unsigned
integers above `i64::MAX` use an eight-byte little-endian OTLP byte value reserved
by transport version 2. JSON payloads have no competing byte-value representation.
At envelope depth 16, container subtrees use UTF-8 JSON bytes prefixed with `mf.json:`
and a NUL byte, keeping protobuf nesting below its decoder limit. Full records remain
self-contained; both ends enforce a maximum JSON body depth of 128.

Bodies larger than 32 KiB are encoded as Protobuf `AnyValue` and split across
`mf.snapshot.fragment` events. Their structured bodies contain `index`, `total`,
and `payload` (bytes). The receiver verifies the assembled digest before admitting
a record. Sequences identify observations, not business values: they make
retransmissions idempotent, allow reordering, and expose missing records. Up to
1,024 incomplete or out-of-order records may wait for a gap to close.

The TUI receiver owns `SnapshotStore`, current state, and complete session history.
Each admitted node snapshot updates an immutable scope/node map, and history stores
the resulting root. Unchanged nodes and map branches remain shared; older roots
continue to expose their original values. Equal completed states do not add history,
while `Started` and `Emitted` retain repeated invocation boundaries. Identical
payloads received for different nodes are not globally interned. Receiver memory
can grow with retained observations; producer dictionary retention is no longer
part of the design. This is in-memory session history, not durable recording.

Snapshot publication uses a dedicated log processor on the same OTLP endpoint,
with 64-record batches and a 128-record queue. The producer waits for a flush every
64 packets to prevent queue overflow during bursts. Export failures disable further
capture and produce a diagnostic without changing the workflow result. Conflicting
retransmissions, missing records, or an incomplete tail leave explicit incomplete
history; previously received snapshots remain available. Capture uses no temporary
files or file polling.

## Shared snapshot capture

Finite and streaming generated runners enable capture with `MF_CAPTURE_SNAPSHOTS=1`.
TUI requests it for either mode through the child environment. Ordinary execution
and local verbosity do not request values. Missing exporters and telemetry-disabled
builds report capture availability without changing business results.

Both modes use the same publisher, version-2 snapshot records, `SnapshotExporter`,
and receiver-owned history. The exporter captures native trace/span context
synchronously before SDK batching. Timestamps describe observation time and are
not unique identities. Since the project has not released, capture follows the current
contract directly. The receiver validates transport and record headers without providing
migration or compatibility layers for earlier development formats.

### Programmatic capture

Attach a `SnapshotRecorder` through an execution context or `StreamOptions.snapshots`.
Callbacks receive redacted immutable values without requiring a telemetry backend.
They run outside scheduler locks and must not unwind. The observer chooses how to
consume, export, or retain these events.

```rust
let publisher = mf_telemetry::capture::SnapshotPublisher::new(move |record| {
    let complete = record["record"] == "end";
    exporter.emit(record)?;
    if complete {
        exporter.finish()?;
    }
    Ok(())
})?;
let capture = publisher.clone();
let recorder = mf_runtime::SnapshotRecorder::new(move |event| capture.record(event));
context.set_snapshot_recorder(recorder);
let result = flow.execute_in_context(&mut context);
publisher.finish();
if let Some(error) = publisher.diagnostic() {
    eprintln!("data history incomplete: {error}");
}
let outputs = result?;
```

Finish publication after execution on both success and failure. Custom callbacks can
collect events directly for tests or embedded observers; they do not need an encoder
or a runtime-owned history API. Receivers independently choose retention policy.

### Secret runtime values

Mark a sensitive `ValueRef` with `into_secret()` before supplying it as a workflow
argument or publishing it as a node output. The marker belongs to the value, not
its port name. Cloning, routing, container assembly, and extracting descendants
preserve it. Marking an entire object or array also marks every descendant; existing
aliases remain unchanged. Mark secrets at their source, before any observation.

```rust
use mf_runtime::ValueRef;

let token = ValueRef::from("credential").into_secret();
let header = ValueRef::from(format!("Bearer {}", token.as_str().unwrap()))
    .inherit_secrets([&token]);
assert_eq!(header.as_str(), Some("Bearer credential"));
assert_eq!(header.to_string(), "\"[REDACTED]\"");
```

`is_secret()` identifies a fully secret value; `contains_secret()` also checks for
secret descendants. `inherit_secrets()` marks a computed value when any source
contains a secret. Nodes and configuration templates must use it when
transforming sensitive values. There is no automatic propagation from every node
input to every output. `ValueRef` and `Shared<T>` preserve markers; decoding into
ordinary owned Rust types or round-tripping through JSON loses them.

Business accessors, equality, type validation, and Serde serialization retain the
original JSON meaning. Serialization and runner business output can therefore
contain secrets. `Display`, `Debug`, and `redacted()` replace secret subtrees with
the fixed string `[REDACTED]`. Fully secret containers hide their keys, lengths,
and descendants; mixed containers retain public fields. The placeholder carries
no original-value hash, prefix, or length and is not a distinct JSON type.

Runtime snapshot callbacks redact inputs and outputs before observation publication,
receiver retention, or OTLP export. Finite and streaming snapshots share this boundary,
including Loop and Iteration scopes. Receivers see ordinary JSON placeholders. Raw strings explicitly copied from secrets into custom errors,
logs, span attributes, or object keys are outside this value-metadata boundary.
Use value formatting or `redacted()` for diagnostics rather than raw accessors or
business serialization. Secret metadata does not provide memory zeroization.

Inputs are captured after validation and before invocation. Task outputs are captured
after publication validation. Producers and event callbacks record each admitted emission,
including earlier outputs when later publication fails. Equal emissions stay distinct;
buffering does not invent an output. Timer/close outputs retain active callback context
without fabricated inputs. Nested work retains its scope and native context. An emission
never implies successful completion; lifecycle telemetry retains execution and message causality.

## Graph presentation

The TUI provides three connection views, cycled with `e` while graph navigation owns input:

| View | Visible connections |
| --- | --- |
| Execution (default) | Task-success edges, output gates, and data bundles, with transitively redundant node pairs hidden |
| Dependencies | Execution connections plus data bundles grouped by node pair and ordinary/exclusive kind |
| Ports | Every original port mapping and execution connection |

The default view preserves dependency reachability, including data-only chains. If `A -> B -> C` already connects two nodes,
the redundant `A -> C` connections are hidden, regardless of connection kind. This only simplifies the display; it does not
change execution prerequisites or input bindings. Dependencies and Ports retain these direct connections.
Data mappings are bundled by node pair and ordinary/exclusive kind unless an explicit execution connection already shows
the dependency.
Independent nodes remain disconnected; the display does not impose a sequential order on them.
The header names the view and separately counts data mappings hidden behind explicit execution connections and transitive
node-pair dependencies hidden from the graph. Selecting a node shows
complete input references, exclusive groups, execution prerequisites,
and consumers in Details. Available selection observations identify the chosen source; missing or truncated evidence
remains unknown. No values or secret payloads are copied into these summaries.

`GraphLayout` uses the complete dependency topology for layers and sibling order, including isolated nodes. Only visible
connections reserve attachments, enlarge boxes, or consume routing work. Bundles retain all member identities; mixed or
incomplete member outcomes are not displayed as uniform success. Success edges have a `success` label and no source
port; output gates have `on` labels. Geometry is deterministic for each scope/view and stays fixed as observations,
selection, or the viewport change.

The browser builds layouts on demand and retains only the current root and current body layouts. Viewports are saved per
scope/view; switching connections preserves the selected node. Re-entering an evicted scope reproduces its geometry.
`GraphLayout::new` retains full-port behavior for widget callers; use `with_view` for an explicit projection.

Each root or body cluster can set `collapsed: true` to start folded; omitted or `false` keeps the cluster expanded.
This is only a default view, not an execution setting: press `c` on a cluster to expand or collapse it.
The TUI keeps those choices as local session state, preserving them across connection-view changes and body folding
without modifying the description. Layout constructors without an explicit collapsed-state argument apply the current
scope's defaults; constructors with that argument use exactly the caller's state, including an empty set or map.
Picture-in-picture layouts remain expanded, so running members of a collapsed cluster are still individually visible.

Node boxes start at four rows: two borders, a title, and a detail line. Compact attachments are spaced
four rows apart. One-to-one connections align input and output rows; fan/join connections stagger
their arrivals so channel crossings stay clear of turns. Boxes grow enough to keep visible
attachments inside their borders. Sibling boxes have at least a two-row gap, rounded to keep their
port grids aligned, and disconnected components have an additional four-row gap. Producers are
routed before downstream nodes, with stable connection identities breaking ties.

If the compact layout leaves unresolved connections, planning may try six-row attachment spacing
once using the scope's remaining geometry, conflict, search, retry, and crossing-storage budgets.
The wider layout replaces the compact one only when it resolves more connections. Reported routing
work includes both attempts, and the selected geometry remains fixed during observation.

Routing work is bounded per described scope: 250,000 geometry items; 4,096 sparse search vertices and
16,384 implicit arcs per search; 8,192 expansions per search and 65,536 per scope; 2,000,000 conflict
checks; 16,384 retained crossings; 128 points per route; two local retry rounds; and a 2,000,000-cell
route coordinate limit. These limits govern optional route planning, independently of the existing
10,000-node description admission limit. Routing counters and deterministic fixtures are available
through `benchmark_routes`; performance reports remain local under `target/edge-routing/`.

`GraphView` draws data and control edges with thin orthogonal lines, clips to a caller-owned viewport, and renders node
status and elapsed time from a state snapshot. Data edges default to cyan, output gates to blue, and Task-success edges
to yellow. Their labels distinguish prerequisites in monochrome. Connections join node borders through `├` output ports
and `▶┤` input ports. Confirmed produced or skipped output ports change the associated edge style; possible lifecycle
loss remains visibly uncertain.

The main canvas shows a bottom-right minimap when the graph exceeds the viewport and the terminal
has enough space. It includes the routed topology, status-colored nodes, the selection, and a white
viewport frame. Press `m` to toggle it; small viewports and picture-in-picture graphs omit it.
`GraphView::minimap(true)` opts widget callers into the overlay without changing graph coordinates.

Glyph-style `·░▒▓` motion distinguishes execution from data movement. Running nodes have a moving
pulse traveling counter-clockwise around the complete node border. Real terminal observations send
that pulse around the border once over 1.2 seconds, then restore the ordinary border. Border pulses
use the same `▓▒░·` density trail and bold terminal-palette styling as connection pulses, retaining the
node's status hue without additional RGB attenuation. Border-to-connection attachments participate
in the pulse and restore their junction glyphs afterward. No full-border flash or fixed terminal
pattern remains. Status markers and colors remain authoritative; uncertain observations do not
animate.

Shade glyph appearance is terminal-dependent. Ghostty may render `▓▒░` as translucent solid blocks
rather than dotted textures; applications cannot reliably query that visual choice. Users who prefer
font-rendered textures can configure Ghostty with `font-codepoint-map = U+2591-U+2593=Menlo`.

Connection pulses represent observed data boundaries, not time spent Running. Finite Tasks pulse
once when inputs have resolved at the destination's Started boundary; exclusive mappings additionally
require the exact selected source/output/input. Live capture supplies the Started observation timestamp;
typed input slots may have moved before values are captured, so missing snapshot payloads are not inferred as missing transfers.
Streaming paths pulse for admitted `Emitted` snapshots containing that output port, including
repeated equal emissions, or a captured Started boundary containing the actual destination input
(for Task stages within a streaming workflow). Buffering does not invent an output emission, and
pure control/success edges do not fabricate transfers.
Execution-view connections can carry pulses for data mappings hidden behind the same execution edge.
Transitively hidden mappings do not invent a substitute path. Pulses expire after 600 ms of observation
time even if the node remains Running or the process has exited. Scoped events require matching
trace/span context, so missing evidence or another pass/item's emission is not presented as a transfer.
Animation does not display payload values, acknowledge consumer completion, or measure wire latency.

LLM cards reserve two extra rows for FTT and Gen / E2E token rates, so receiving results does not move
the graph. The node details explain the timing windows, report observation coverage, and list each
call's model, purpose, and performance. Request events supply timing and provisional call facts before
the node's `usages` snapshot arrives, correlated by the request-start event's exact trace/span identity.
Repeated stream invocations and Loop passes retain their own identities; missing events or legacy
telemetry display `—` rather than borrowing another invocation's results.
Collapsed clusters retain their existing aggregate status without combining member performance.

Edges use ordered integer channel tracks and reserved passages for connections spanning multiple layers.
Obstacle-aware search and bounded local retries handle blocked routes. Completed routes avoid boxes,
labels, arrows, and shared collinear segments. Remaining perpendicular crossings have an explicit
upper/lower marker: both edges stay continuous, with only the upper stroke doubled at the crossing
(`╪` for a horizontal upper edge, `╫` for a vertical upper edge).

Data edges pass above control edges; equal kinds use stable connection identities. Crossing layers
and glyphs do not change when observation colors change. Crossings indicate independent connections,
not junctions. Each marker reserves a three-cell footprint along the lower edge: one column by three rows
when the upper edge is horizontal, or three columns by one row when it is vertical. Panning and
resizing clip the same planned geometry, including partially visible node text and Unicode labels. A wide text glyph that cannot fit completely at the viewport boundary is blanked so it cannot overwrite an adjacent pane.

If display limits prevent a safe route, the graph shows a separate unresolved-connections warning.
Select an incident node with Tab/j/k to inspect its endpoint IDs, port names, edge kind, and reason in
Details (press `d` to open); PgUp/PgDn scroll those details. The connection remains in the graph metadata even though its
unsafe path is not drawn. This warning does not change workflow results or telemetry completeness.
Layout is deterministic per described scope and connection view; the CLI terminal loop owns
scope navigation, panning, status banners, diagnostics, and terminal cleanup.

## Local TUI execution

Compile a workflow executable, then launch it from an interactive terminal:

```sh
mf compile examples/if-else.json --output ./if-else
mf run ./if-else --tui
```

`mf run` requires terminal stdin and stderr. Stdout can be redirected: the CLI reserves it for the runner's byte-for-byte
output after the final view closes. New runners are inspected directly through their embedded ELF64 or Mach-O64
manifest without starting a process. Container metadata reads are limited to 1 MiB, with at most
4,096 sections/load commands and 1,024 bytes per section-name lookup; manifest payload and padding have separate bounds.
Executables missing that section must be recompiled. Unsupported containers, ambiguous sections, invalid ranges,
and corrupt records fail without launching an inspection process. Preflight validates matching workflow identities, startup parameters,
and declared resources before starting the receiver or execution process. Older finite descriptions remain supported;
older streaming descriptions require recompilation. A fresh run ID and loopback OTLP/HTTP receiver are prepared before launch. The
execution child receives these session settings; inherited `OTEL_EXPORTER_OTLP_*` settings, including remote
endpoints and headers, are removed from the child environment. The parent environment is unchanged.

Pass startup arguments directly as `--node.port VALUE` after the TUI options. The JSON transports
`--inputs '<JSON>'` and `--inputs-file <PATH>` accept flat qualified keys and cannot be combined with
named parameters. Inputs accept at most 1 MiB. The CLI validates parameters and forwards a canonical
copy through a private temporary file kept alive for the child.

The TUI keeps terminal input for controls and launches the child with null stdin.
File-reading sources therefore need a path.
Preflight checks the declared resource requirements for built-in and external nodes alike.

```sh
mf run ./read-workflow --tui --read.path /data/events.txt
mf run ./stream-batch --feed.path /data/events.txt
```

The graph shows the selected connection view, node status, elapsed time, and confirmed branch outcomes.
The graph uses the full width by default. Press `d` to show or hide Details; Esc closes visible Details
before navigating back. The footer shows only common controls. Press `?` in the graph or tracing view
for the remaining shortcuts, and `?` or Esc to dismiss help. Help consumes navigation keys while open.
The header keeps the observed workflow outcome separate from the child process result. Arrow keys
pan; `f` resets the viewport; Tab, `j`, and `k` select a node for details. `e` cycles connection views.
Left-click a visible graph node to select it and update its scope and any open Details, including nodes
inside expanded bodies. Clicks do not open Details or change history automatically. Wheel up/down pans
the canvas vertically; horizontal wheel events pan horizontally. Mouse input over headers, Details,
running-node PiPs, the visible minimap, help, or the tracing/log view does not pan or select the
underlying canvas. These controls also work in the chat inspector, but not the compact read-only Flow
overview. Mouse folding is not supported; use the existing keyboard shortcuts to expand
or collapse bodies. Left-drag across any pane (graph, Details, OTEL traces/logs, or remote
attach dashboards and modals) to highlight a viewport text selection, then right-click (or
press `y`, `Ctrl+Y`, or `Ctrl+C` while selected) to copy it to the clipboard; press `Esc` to
clear the selection.
When at least two display nodes run concurrently in the current scope, picture-in-picture local graphs
center on and highlight each running node without changing the main graph's selection, pan state, or
layout. New PiPs expand upward into their slots over 200 ms. When a PiP is no longer needed, it
shows its last active view as `Recent` for 600 ms, then retracts over 200 ms. This also applies when
the ordinary execution view drops below two running nodes. The main graph shows observed state
changes immediately. The grid adapts to the available terminal area, giving running nodes priority
over retained PiPs and reporting any running nodes that do not fit as `+N more`. Expanded bodies
with running descendants do not add duplicate live PiPs for the same branch.
Running members of folded clusters and bodies remain visible in separate PiPs through a shared fully
expanded PiP layout; folding the main graph does not hide them. PiP titles include the body path to
distinguish nodes with the same ID in different scopes. The compact chat Flow execution panel uses the
same PiP grid alongside its default-view root overview and keeps a single running nested Call node visible.
PiPs follow the deepest active runtime scope, including named Router branches and dynamic calls through
Flow-valued edges. Dynamic PiPs use the target's existing definition layout with invocation-local node
states; they do not move the main graph's selection or mark the producer's static body as executing.
Parallel items and invocations of the same definition retain separate PiPs, and active descendants
replace their waiting invokers rather than adding duplicate parent panels.
Declared node clusters show a labeled boundary and a wrapped annotation inside the graph and in Details.
Cluster boundaries, member node borders, and labels share a stable color from a six-color palette.
Node titles and status markers retain their execution-state colors. Annotations wrap at word boundaries;
words wider than the available line are split at grapheme boundaries. Explicit newlines and initial indentation are preserved.
Expanded cluster labels stay at the top of their visible region while panning, clipping to the available width.
The graph hides a cluster's annotation while its label is displaced from its original position.
Connection routing treats expanded cluster boundaries as barriers: routes leave and enter through member ports and may
cross a frame perpendicularly, but never run along or turn on it. Pass-through crossings keep the frame line with a
`┼` junction, so annotations and titles remain legible without hiding the connection.
Aligned ports use a straight connection when collision checks allow it, including connections spanning multiple columns.
Press `c` to collapse or
expand the selected node's cluster; collapsed clusters render as one aggregate node, remap external
connections, and hide internal connections. On a body owner, `c` cycles its display view and `l` expands it directly.
An owner whose body contains statically bound Router routes has an intermediate summary (`[~]`): it hides the
enclosing orchestration and displays the outermost bound route subgraphs under the owner, labeled by route name.
A `builtin.router` with static routes has only two views. Half-folded (`[~]`), it shows the nodes and connections
of each route inline; nested bodies keep their own fold state. Fully folded (`[+]`), it hides all routes.
On the Router, `c` toggles between these views and `l` opens `[~]`; there is no separate `[-]` view.
Across `--tui`, chat Inspect, and the chat Flow execution panel, bodies start in the summary view (`[~]`),
falling back to folded (`[+]`) when there are no statically bound routes. For example, the DeepSeek
`agent` call starts at `[~]`, showing `search` and `fetch` without the Agent Loop and dispatch chain, and the context
example's `conversation` call starts at `[~]`, showing `calculator`. Dynamic Flow values do not create summary bodies;
their active invocations continue to appear in PiPs and Details.

A summary keeps the route's original scope and observation identity. It does not change cluster
folding, external edges, or the separate PiP layout. Tab selects the displayed nodes. `h` or Esc
folds the selected open body or its nearest visible enclosing body; Esc closes visible Details
first. `[` and `]` inspect older and newer retained pass
frames or Iteration items for the selected node's scope, with nested bodies following their enclosing pass.
New lifecycle and Iteration detail events focus and reveal the deepest visible node; collapsed bodies focus their owner.
Retained history and manual panning stay stable until new lifecycle evidence arrives.
Iteration item headers include their invocation ID; retained detail gaps, conflicts, and overflow counts appear in Details.
The detail pane shows active and completed pass counts, stop reason, and any hidden older detail. Streaming details also show observed invocation/completion/result counts, Batch state,
message identity, unresolved outcomes, and final workflow totals. Loop pass headers include their owning
invocation so repeated paths in different messages remain distinct. `q` has no action while the workflow runs. Ctrl-C
requests interruption, and a second
Ctrl-C or the two-second deadline forces termination. After the runner exits, the view stays open
until `q`, Enter, Esc at the root with Details hidden, or Ctrl-C. With help open, `q`, Enter, or Esc
only dismisses help. The terminal is restored before the captured stdout is
copied to CLI stdout.

Press `v` to open OTEL Tracing for finite and streaming runs. The span tree groups records by
trace and parent span IDs and orders siblings by start time. Children received before their parents
remain visible and move under them when they arrive; selection stays attached to the same span.
Spans appear after completion and export. Use `j`/`k` or Up/Down to select, Home for the first
entry, and End/`f` to follow the last entry in tree order. `v` or Esc returns to the graph.

Span, log, and Data timestamps use `YYYY-MM-DD HH:MM:SS.nnnnnnnnn UTC`, retaining nanosecond
precision. Missing timestamps appear as `Not set`. Durations and span event offsets use adaptive units.

Tab switches the selected span's right-hand pane:

- **Details** shows timing, status, IDs, attributes, span events, links, resource, and scope metadata.
- **Data** lists the selected invocation's reconstructed snapshots in both modes. Each row
  identifies node, outcome, capture sequence, and timestamp. Select a row to inspect decoded
  inputs, outputs, skipped ports, errors, scope, and native context. Matching uses exact
  native trace/span IDs; repeated node names do not substitute for invocation identity.
- **Logs** shows independent LogRecords associated with both the selected trace and span IDs. Press
  `l` to focus that list and select a record for its timestamp, severity, body, attributes, and metadata.

Press `g` to switch between spans and session-wide LogRecords. Session logs remain available before
spans finish, when spans are unsampled, or when records lack a retained span. In session log mode,
Tab switches Logs and Data. Session Data lists all reconstructed snapshots in either mode,
including producer emissions received before span export. Missing native context remains
visible without an inferred span. Span events remain part of Details rather than becoming LogRecords.

In span Data, press `l` to focus the record list; session Data already focuses its list. Use `j`/`k`
or Up/Down to select, Home for the oldest retained row, and End/`f` to resume tail following.
PgUp/PgDn page a focused Data list by ten records; otherwise they scroll the value preview.
Selection follows the capture sequence as new entries arrive. Scope changes reset following.
The value preview is capped at 64 KiB, preserves UTF-8, escapes terminal controls, and marks
preview truncation while leaving the admitted value in storage. Lists and capture diagnostics
refresh throughout collection and remain inspectable in the finished view.

Both finite and streaming TUI children receive `MF_CAPTURE_SNAPSHOTS=1`, including when
inherited environment variables attempt to disable capture. Values remain opt-in outside TUI.

The CLI keeps at most 256 MiB of stdout in a private temporary spool and 1 MiB of recent stderr. It drains both pipes
without waiting for a frame. If stdout capture fails or reaches its limit, the CLI stops the process group, displays the
incomplete output state, and delivers any recoverable prefix after leaving the TUI. A failed final stdout copy is
reported separately from the child result. Stderr history eviction is counted and shown. Missing OTel records never
change the runner's exit result: the footer distinguishes known sequence gaps, local drops, and an unverified tail when
the final lifecycle record is absent. Trace/log display drops and diagnostic truncation are separate indicators.

### Preview a workflow description

Inspect a compiled executable's described graph without running the workflow:

```sh
mf run ./if-else --preview
```

`--preview` implies terminal presentation. It reads the embedded manifest only, so no child process, observation
receiver, startup-argument validation, or resource check participates. `--chat`, `--inputs`, `--inputs-file`, and
named `--node.port` parameters are rejected instead of being silently ignored, and workflows with an active stdin
requirement remain previewable.

Linked built-in Flows are previewable without a compiled executable. `mf flows` lists the qualified names registered
by the packages linked into the CLI, and `mf flows <name>` presents that Flow's described graph:

```sh
mf flows
mf flows mf-chat.agent
```

Built-in previews resolve the registration's definition, including its declared child Flows, and describe the resulting
graph in memory. They build no dependency project, run no node factory, and require no lockfile or source directory.
Names are reported as `package.name`; an unknown name fails with the listing command rather than a partial match.

The preview reuses the ordinary graph presentation: connection views, body folding, clusters, details, bindings, help,
mouse routing, and every navigation key behave as they do during observation. Because nothing runs, the header
identifies the preview and its display-node count instead of a workflow outcome, process phase, or elapsed time, the
footer offers only `q close`, and absent lifecycle records are never shown as completed, skipped, or failed. `q`,
Enter, Esc when no overlay or body consumes it, or Ctrl-C close the preview without a workflow result.

For simulated lifecycle events, run the graph preview fixture from an interactive terminal to see node starts,
completions, elapsed time, and an inactive branch:

```bash
nix develop --command cargo run -p mf-tui --example graph_preview
```

Export static routing fixtures with `graph_preview -- --dump`, adding `--crowded` for mixed dense
connections or `--body` for the same fixture inside a Loop body. Inspect crossing orientations and line kinds with
`graph_preview -- --crossings`, adding `--color` for a status-color sample. These export modes run
without an interactive terminal.

Arrow keys pan the graph, `f` returns to the origin, `m` toggles the minimap, and `q` or Esc closes the preview. The preview uses fixture events and does not launch a compiled runner.

See [compiling workflows](compiling.md) for executable commands, endpoint settings, lock migration, and build prerequisites. Automatically generated metadata excludes configuration and business values. Arbitrary plugin failure messages can contain sensitive text and are not automatically sanitized by this contract.

## Streaming observations

Streaming descriptions use event schema `8`, or `10` for Flow-origin-aware descriptions, decoded with
`mf_telemetry::stream::StreamRecord`. Finite lifecycles use `7` or Flow-origin-aware `9`. Session admission
selects the protocol and reducer from the description and rejects incompatible lifecycle records. Existing runners using retired schemas
require recompilation for TUI use.

A streaming instance has one workflow/run identity and a checked, monotonically increasing lifecycle
sequence independent of workflow structure. The producer retains counters and shared graph
metadata, while export buffering remains bounded; it does not retain prior message histories. A sequence
is reserved before encoding or export, so failed delivery leaves a gap. A terminal event records its own
final sequence. Counter exhaustion stops trustworthy lifecycle emission without wrapping identifiers or
changing business execution; consumers cannot claim a complete terminal stream in that case.

Node and Loop records include a structured `stream` body with an invocation ID, trigger, optional
message identity, and optional parent invocation ID. Triggers are `startup` for startup-frame invocations, `message` for emitted-message task steps, and
`input`, `timer`, or `upstream_closed` for other callbacks. Startup, timer, and close invocations have no
external input message. Message identity combines a domain with that domain's sequence. Invocation IDs and
message sequences are canonical unsigned decimal strings so OTel encoding cannot round large values.
The lifecycle sequence retains the nonnegative signed OTel counter representation.

Initial producers use `startup`; message-driven producers use `input` for their invocation, including time waiting
for output capacity. The runtime carries the node span onto the producer worker. Successful completion
reports the number of admitted emissions and their produced ports; downstream messages have their own
identities and can run before production ends. Send validation failures report the `publication` phase,
while producer errors and panics report `execution`. Invalid sends fail the instance even when caught
by plugin code. Terminal observation waits for producer cleanup and output delivery.

Successful node completion includes `emission_count`. A Batch input can succeed with zero emissions;
that does not imply downstream execution or completion of the accepted input's business processing.
`mf.batch.buffered` reports the current item count. `mf.batch.flushed` reports the output message,
item count, and `size_exceed`, `timeout_exceed`, or `upstream_closed` reason. Automatic metadata includes
no collected values, node configuration, or unbounded list of constituent input IDs.

Node and Loop-pass spans carry `mf.stream.invocation`, and applicable `mf.stream.domain`, `mf.stream.message`, and
`mf.stream.parent_invocation` attributes. Loop paths remain scoped to their containing message.
Iteration item/body logs retain their existing `mf.iteration` scope and outer-sequence independence,
and gain the containing stream identity. Body nodes receive distinct invocation IDs, including when
item indices or Loop paths repeat in a later message. Native span parentage follows workflow, node, Loop pass,
Iteration item, and body scopes.

The final workflow outcome is `succeeded` or `failed`, with aggregate startup-frame,
emitted-message, completed-frame, and delivered-output counters. Startup traversal counts as one frame;
producer lifetimes remain active independently until their output domains close. Completion follows drain and output
acknowledgement, including the final stdout record. Failure preserves its phase and available node
identity. An earlier missing node outcome remains unknown when a later message succeeds. Consumers
should bound retained detail and distinguish local history eviction from lifecycle transport loss.

The stream reducer retains 4,096 sequence witnesses, up to 4,096 unresolved invocations, 64 recent
completed invocations, and 64 Loop pass details. Each retained pass has compact per-node status and up
to 64 detailed node records. Contiguous verified sequences and completed Loop prefixes compact into
counters. Losing old display detail does not invalidate lifecycle completeness. An ancient retransmission
outside the witness window is ignored and counted as unverified; its payload cannot be compared with
retired evidence. Exhausting the transport reorder window permanently prevents verified completeness.
Display-retention overflows are reported separately and preserve already received transport evidence.
Repeated node invocations keep separate identities; node totals describe observed activity, while final
workflow totals come from the terminal record. Missing outcomes remain visible even after later successes.

For in-memory execution, create an observation with `CompiledWorkflow::start_stream_observation`, then
pass it in `StreamOptions.observation` to `mf_compiler::start_stream`. This includes preparation in the
observed lifetime. Providers remain caller-owned; use bounded, nonblocking processors and shut them down
after joining the instance. Generated runners configure the existing bounded OTLP/HTTP providers and
attempt bounded shutdown on success and failure. Disabled export, queue pressure, and unreachable
Collectors do not change workflow results or trigger retries.

Programmatic `StreamOptions.snapshots` uses the common notification handle; publication
belongs to the observer and historical retention belongs to the receiver. `MF_CAPTURE_SNAPSHOTS=1` selects the same backend in either runner mode.
Validation and description modes remain free of execution and ignore capture/export setup.

## Isolated task observations

A selected task uses a finite operation description containing that root at position zero, no external
execution edges, and only its required Loop body descriptions. Its identity hashes the original workflow
identity, exact target ID, and isolation format. Different targets and whole-flow execution have distinct
identities; supplying different port or context values does not change a selected operation's identity.
The root span carries `mf.workflow.original_id` and `mf.node.target_id` for correlation with the containing
flow. Automatic descriptions and lifecycle metadata still exclude configuration and business values.

`NodeTarget::start_observation` starts this scope before preparation. Unrelated factory failures retain
preparation diagnostics without inventing a target or provider lifecycle. A successful ordinary selected
Task emits the selected node lifecycle; a selected Loop adds its body lifecycles and pass paths. Iteration retains one outer lifecycle and its existing item detail records. Neighboring nodes are
absent from the selected description and do not receive synthetic skip or completion events.

Opt-in snapshots belong to the finite selected operation, including when its Task is selected from a
streaming binary. Snapshot export must use the selected description's identity. Whole-stream invocation
uses the same snapshot recorder and exporter with its own workflow/run identity. Export and snapshot sink failures retain existing bounded
cleanup and diagnostics without changing business results or exit status.

### Shared Data history

`mf.snapshot` records reconstruct one `SnapshotStore` independently of raw log/span retention
and lifecycle reduction. Both Data list scopes read that same history. The receiver retains
native correlation, sequence, and timestamp alongside each admitted snapshot entry, including
entries without a retained span. It caches views until new capture evidence arrives.

Received node snapshots and historical roots remain available for the collected session;
there is no stream-only eviction or omission policy. Missing records, conflicting evidence,
invalid node payloads, or an absent end record produce explicit capture diagnostics without
changing workflow outcomes or lifecycle integrity. A gap waits for ordered reconstruction
rather than presenting a partial observation sequence as complete. Already reconstructed
history remains available after collection finishes.

## Exclusive input provenance

Descriptions mark each candidate data edge with `exclusive: true`; candidates sharing a target
input form one group. Ports view renders them individually; Dependencies view bundles matching node pairs and retains
group members in Details. Exclusive connections use magenta and an `exclusive` label.
`mf.node.started` and `mf.node.skipped` may include `selected_inputs`, containing only `input`,
`source_node`, and `source_output` identities. Empty selections are omitted for compatibility.
Iteration body logs carry the same identities in `mf.input.selections`. Values and secrets are
not copied into these records. Selection belongs to the consumer's frame or body invocation.
An unselected candidate is not a skip cause when another candidate successfully binds the input.

## Call scope observation

Call scopes use the existing observation description structure. Descriptions with subgraph support
recognize `workflow.call` bodies alongside Loop bodies. Iteration bodies retain their existing version rules.
`ScopePathEntry::Call` serializes as `{"call_id":"title"}`; `ScopePathEntry::Loop`
retains the existing `loop_id` and `index` fields. The `LoopPathEntry` type alias remains available,
but Rust struct literals must migrate to `LoopPathEntry::Loop { loop_id, index }`.

`mf.call.started` and `mf.call.finished` bound a child invocation, and child lifecycle events
retain that call path. A completion reports a completed or failed outcome. Delivery completeness comes from the
transport envelope; absent child outcomes remain Unknown after completion. Calls do not emit Loop passes or Loop summaries. Stream records retain the containing
message and invocation identity.

The TUI expands call graphs inline and shows their node outcomes. Snapshot scope paths retain
Call identities and redact secret values. Nested calls use ordinary `mf.node` spans under the
calling node's native span context. Scope paths identify lifecycle and snapshot locations even
when spans are not sampled; they do not define a separate tracing hierarchy.
The protocol can describe calls independently of an execution engine that produces them.

### Calls through Flow-valued edges

First-class callable values separate the invocation site from the definition's owner. Description
version `2026-11-09` supports a Flow scope frame with an actual `call_id` and a `definition` origin:

```json
{
  "call_id": "apply",
  "definition": {
    "workflow_id": "<owning workflow identity>",
    "path": ["<producer's compiled child scope key>"]
  }
}
```

The origin path is an absolute sequence of existing compiled child-scope keys, not a JSON Pointer or
an executable lookup string. A receiver inside A can invoke B defined at the root without inventing a
B child beneath A. The runtime path still contains the enclosing call/loop/item correlation; the
definition cursor switches to B for subsequent node and nested scope validation. Validation checks
the callsite, owning workflow identity, and target body before accepting the scope.

For native dynamic Calls, the compiled description retains B's definition at its producer. The metadata
reference cannot manufacture or select an executable; execution uses the native handle that arrived
through the edge.

Compiled tool dispatch retains the explicitly authored Router. The compiler follows caller-owned Flow
constants and native-map wiring across Call boundaries, binding each static route as a Router child.
It does not expand the Router into Call nodes or rewrite the authored branch topology.
`body_paths_for_node` exposes every route body before execution through the normal description
contract. The selected child uses Call's shared invocation implementation and ordinary Call scopes,
including item correlation and nested-body detail. The TUI needs no runtime invocation cache, graph
reconstruction, or producer-body projection. Disabled and unused branches remain visible as
unexecuted bodies. Updating `%<router>.enables` never adds or removes static definitions; an optional
runtime `flows` map is provenance only and cannot substitute an executor.

Snapshots replace callable payloads with `"<Flow>"`, or `"[REDACTED]"` when secret. Business JSON
serialization does not use this placeholder: it rejects executable values.

## Remote observation and workflow service mode

`mf-cli` can host any compiled workflow executable as a long-lived HTTP + WebSocket service while
preserving the full local OTLP observation pipeline:

```sh
# Standby workflow service on TCP or Unix socket
mf run ./runner --serve --listen 127.0.0.1:8787 --generate-token [--node.port value...]
mf run ./runner --serve --socket /tmp/mf-wf.sock

# Resident (autostart) workflow service with automatic restart on failure
mf run ./runner --serve --autostart [--restart-policy never|on-failure|always] --listen 127.0.0.1:8787

# Attach the terminal UI to trigger, inspect, or cancel runs
mf attach http://127.0.0.1:8787 --token <TOKEN> [--run <RUN_ID>] [--no-observe]
mf attach unix:///tmp/mf-wf.sock
```

Inside the server, `LoopbackReceiver::bind_with_tap` taps raw OTLP/HTTP protobuf trace and log
payloads emitted by each child runner and buffers them per run in a memory-bounded ring
(`ObservationBuffer`). Subscribed WebSocket clients receive `ObservationStarted` followed by compact
binary OTLP frames (`mf-protocol`) and feed them directly into `ObservationReader::detached`, so the
remote TUI renders the exact same Graph, PiP, Traces, Logs, Data snapshots, and node performance
views as local `mf run ./runner --tui`.

In remote workflow attach mode, clients can inspect the workflow's `WorkflowInputSchema` (with
secret defaults redacted), launch new runs with `n`, switch between active and historical runs with
`r`, view and manage scheduled tasks (pause/resume, delete, or jump to their latest run) with `s`,
cancel an active run with `x`, reload the executable on disk with `R`, or detach cleanly with `q`
without stopping in-flight server work. Local `mf run ./runner --tui` runs the same architecture
over an ephemeral private loopback server while retaining stdout spooling and the child's exit code.

## Multi-flow server mode (`mf serve`) and `mfn-server` nodes

`mf serve` starts a unified multi-flow HTTP + WebSocket server (`ServerMode::MultiFlow`) capable of
hosting multiple workflow and chat executables concurrently in a single process. Single-flow
`mf run <exe> --serve` / `--tui` / `--chat` runs on the same underlying hub locked to one flow.

```sh
# Start a multi-flow server with initial workflow, resident autostart, and chat flows
mf serve \
  --flow echo=./echo-runner \
  --autostart-flow watcher=./watcher-runner --restart-policy on-failure \
  --chat-flow assistant=./chat-runner \
  --state-dir ./server-state \
  --listen 127.0.0.1:8787 \
  --generate-token

# Start empty and register or compile flows dynamically over HTTP
mf serve --socket /tmp/mf-server.sock --no-persist

# Attach the terminal UI to a multi-flow server (interactive dashboard or direct flow/run/session)
mf attach http://127.0.0.1:8787 --token <TOKEN>
mf attach http://127.0.0.1:8787 --token <TOKEN> --flow echo [--run <RUN_ID>]
mf attach http://127.0.0.1:8787 --token <TOKEN> --flow assistant [--session <SESSION_ID>]
mf attach unix:///tmp/mf-server.sock --run <RUN_ID>
mf attach unix:///tmp/mf-server.sock --session <SESSION_ID>
```

- **Remote multi-flow TUI attachment:** `mf attach` connects directly to `ServerMode::MultiFlow`
  servers. Without `--flow`, `--run`, or `--session`, it opens the live multi-flow dashboard showing
  all registered workflow and chat flows, autostart/model metadata, recent cross-flow runs, and
  scheduled jobs updated over WebSocket (`Enter` opens a flow, jumps to a run, or opens a
  schedule's latest run/session, `Tab` switches between Flows, Runs, and Schedules panes, `p`
  pauses/resumes a schedule, `d` deletes a schedule with confirmation, `R` reloads, `C` recompiles
  and reloads a compiled flow, `x` cancels a running workflow, `g` refreshes, and `q` detaches).
  Passing `--flow <NAME>` opens that flow directly; passing `--run <ID>` or `--session <ID>`
  resolves the owning flow automatically. While inside an attached workflow flow, press `s` to
  inspect/manage its schedules or `F` to return to the multi-flow dashboard; while inside an
  attached chat flow, run `/schedules` (or choose `Schedules` from `Ctrl+P`) to inspect/manage its
  schedules, or press `Ctrl+F`, run `/flows`, or choose `Switch flow` from `Ctrl+P` to switch
  flows.
- **Flow registry API:** `GET /api/v1/flows`, `GET /api/v1/flows/{flow}`, `POST /api/v1/flows`
  (register a compiled executable), `POST /api/v1/flows/compile` (compile a workflow JSON file or
  inline definition on the server via `mf-compiler` and register it), `DELETE /api/v1/flows/{flow}`,
  and `POST /api/v1/flows/{flow}/reload` (with optional `?recompile=true` for compiled flows).
- **Resident (autostart) workflow flows:** Workflow flows can set `autostart: true` and an optional
  `restart_policy` (`never`, `on_failure` by default, or `always`, with exponential backoff starting
  at 1s up to 60s and resetting after 60s of healthy uptime) via `--autostart-flow` / `--restart-policy`,
  single-flow `mf run <exe> --serve --autostart`, or `POST /api/v1/flows` / `POST /api/v1/flows/compile`.
  Autostart flows launch automatically on server startup (including restored persisted entries) and on
  dynamic registration, expose `autostart` and `restart_policy` in `WorkflowServerInfo`, cancel and
  restart cleanly on `reload`, and stop restarting when manually cancelled via `cancel` or unregistered.
- **Flow-scoped execution:** workflow runs are served under `/api/v1/flows/{flow}/runs*` (and
  aggregated under `/api/v1/runs*`), while chat sessions are served under
  `/api/v1/flows/{flow}/sessions*` and `/api/v1/flows/{flow}/models*`.
- **Persistence and SQLite observation store:** unless `--no-persist` is passed, registered flows
  are atomically persisted to `<state-dir>/flows.json` (mode `0600`, guarded by an exclusive
  `server.lock`) and automatically restored on restart, alongside managed compiled artifacts, build
  caches, and per-flow chat SQLite databases. Workflow run history, outputs, raw OTLP protobuf
  frames (Layer 1 lossless replay), and decoded structured `observation_spans` / `observation_logs`
  indexes (Layer 2 SQL query) are persisted in `<state-dir>/observations.sqlite` (SQLite WAL mode,
  mode `0600`, foreign-key cascading retention bounded to `500` completed runs by default, and
  automatic startup reconciliation of interrupted runs). Historical runs, outputs, and full
  WebSocket OTLP observation replays remain available after server restarts and in-memory buffer
  eviction.
- **Structured trace and log queries:** `GET /api/v1/runs/{run_id}/spans`
  (`?name=&trace_id=&span_id=&parent_span_id=&status=&status_code=&node_id=&min_duration_ns=&contains=&offset=&limit=`),
  `GET /api/v1/runs/{run_id}/logs`
  (`?scope=&event_name=&severity=&severity_min=&trace_id=&span_id=&node_id=&contains=&offset=&limit=`),
  and flow-scoped `/api/v1/flows/{flow}/runs/{run_id}/{spans,logs}` query indexed OTLP spans and
  log records directly from `observations.sqlite` (including `has_more` pagination and chat turn
  observation runs).
- **Scheduled task management:** `GET/POST /api/v1/schedules`, `GET/PATCH/DELETE /api/v1/schedules/{id}`,
  and flow-scoped `/api/v1/flows/{flow}/schedules*` manage recurring and one-shot schedules using
  fuzzy window expressions (extended 5-field cron with `L`/`W`/`#`/`~`/`H` and trailing `~dur`/`±dur`/`+dur`/`-d1+d2`,
  shorthand macros `@hourly`/`@daily`/`@weekdays`/`@weekends`/`@weekly`/`@monthly`, fuzzy intervals
  `@every`, and one-shots `@in`/`@at` with optional `tz=<IANA>`). Schedules persist atomically in
  `<state-dir>/schedules.json` (mode `0600`), support temporary pausing via `enabled: false`,
  automatically detect workflow vs. chat target flows, and back off within the active firing window
  when concurrency limits or chat sessions are busy.
- **Built-in management nodes (`mfn-server`):** workflows can manage server workflow runs, chat
  sessions, and scheduled tasks natively using `builtin.server.run_start`, `run_list`, `run_get`
  (fast query when `wait=false`; optional blocking `wait=true` and `include_output`), `run_cancel`,
  `run_spans`, `run_logs`, `chat_list_sessions`, `chat_create_session`, `chat_get_state` (fast query
  when `wait=false`; optional blocking `wait=true`), `chat_submit_turn`, `chat_cancel_session`,
  `chat_messages`, `schedule_create`, `schedule_list`, `schedule_get`, `schedule_update`, and
  `schedule_delete`.
  Each node supports `http://`, `https://`, and `unix://` endpoints via `ConfigTemplate`, optional
  secret bearer tokens (`token` template or `token_env`), per-call `timeout_ms` overrides (with
  separate 10s fast-query and 300s wait defaults), and runtime cancellation.
