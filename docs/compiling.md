# Compiling workflows

To include validated workflows in an existing Rust application or library, see
[Embedding workflows](embedding.md).

## Build the CLI

```sh
nix build .#miniflow
```

The executable is available at `./result/bin/mf`. Distributed CLI builds resolve SemVer-compatible (`^<cli-version>`) `mf-runtime`, `mf-compiler`, and `mf-telemetry` packages from crates.io. Matching support packages must be available before distributing the corresponding CLI release. No source-checkout discovery is performed.

## Compile and run

With Cargo, a compatible Rust toolchain, CMake, a C compiler, and the declared node dependencies available:

```sh
mf compile flow.json --output ./flow
./flow
mf run ./flow --verbose
mf run ./flow --tui
mf run ./flow --preview
mf compile flow.json --output ./flow --locked
```

The output directory must exist. A successful first build creates `flow.lock`. See [workflow definitions](workflows.md) for dependency sources, features, and lock behavior. Native libraries required by plugins must be installed separately.

`./flow` runs standalone without a terminal. `mf run ./flow` validates the embedded manifest and
launches the same executable. Both write business results directly to stdout (one JSON object or
ordered JSON Lines); diagnostics stay on stderr.
Neither `producer | ./flow` nor `producer | mf run ./flow` supplies workflow data.
Pass startup arguments or an explicit source file instead. Recompile older runners before running them:
`mf run` requires a current embedded manifest and will not launch a script or fall back to inherited stdio.
An embedding host can independently supply startup inputs, consume output records or structured
diagnostics, and bind declared Calls through [local RPC](workflows.md#optional-hosted-io);
standalone execution does not start a listener or perform a handshake.
Generated Unix runners handle SIGINT and SIGTERM by cancelling the active run, including
streaming and `--node` execution. Cooperative nodes can release their resources before
the runner exits with status 130 (SIGINT) or 143 (SIGTERM). A second interrupt forces
immediate exit with the corresponding status, including during cleanup or startup.
Embedded runtime calls do not install process-wide signal handlers.
Use `-v` or `--verbose` with either `mf run ./flow` or `./flow` to print execution details on stderr:

| Option | Execution diagnostics |
| --- | --- |
| `-v` | Readable workflow/node progress, outcomes, timings, Loop passes, and stream context. |
| `-vv` | Summaries plus event name/sequence, workflow ID, and available node position/kind. |
| `-vvv` | Complete existing lifecycle `WireRecord` as compact JSON, including available trace context. |

Clustered flags and repeated `-v`/`--verbose` accumulate, with totals above three selecting the highest level.
`mf -v run ./flow -vv` selects level three. A consumed input value such as `--read.path -vv` remains a string value.
Readable summaries use elapsed and node-duration milliseconds, one-based Loop passes, full unsigned stream IDs,
and escaped identifiers/errors. The run ID appears at workflow start; full JSON retains the original record fields.
Results remain on stdout and diagnostics contain execution metadata rather than input/output values.
While a node is running, every positive level prints a readable `still running` reminder every 60 seconds. Higher
levels identify its original start event. Completion, failure, and observation cleanup stop its reminders.
These reminders also work with `--no-telemetry` and do not add OTLP lifecycle events.
Place CLI options before named workflow parameters, for example `mf run ./flow -v --read.path data.txt`.
With `--tui`, verbose runner diagnostics appear in the TUI's captured stderr history.
`mf run ./flow --preview` inspects the embedded graph description without running the workflow, and
`mf flows` / `mf flows <package.name>` list and inspect the built-in Flows linked into the CLI; see
[local TUI execution](observability.md#local-tui-execution).
`mf compile flow.json --output ./flow --verbose` reports compilation options, elapsed time, and the retained project;
any positive verbosity enables that compilation summary.
Recompile existing executables to add the runner's verbose option.

Use `mf compile flow.json --output ./flow --no-telemetry` for a smaller runner when live observation is unnecessary.
It retains workflow execution and the embedded manifest, and omits the runner's OTLP SDK and HTTP client.
Verbose stderr diagnostics still work without a collector or OTLP support. This runner does not export the lifecycle
events used by `mf run --tui`. Omit `--no-telemetry` to keep live TUI observation support.
Generated runners disable `mf-compiler`'s `codegen` feature; the compiler CLI enables that feature by default.

The CLI checks graph structure in every scope and generates fixed node orchestration, including structured repeated execution for Loop bodies, then compiles one runner
using `cargo build --release --locked`. Its build script checks registered kinds, configuration, inferred
port types, and port contracts without executing node operations. Only a successfully built binary is installed.
A constant such as `[1, "x"]` connected to a `List(Int64)` input fails build validation at `/1`, even on an inactive
branch. No validation process is launched after compilation.

The generated executable embeds the graph metadata and node configuration. Node configuration is emitted as Rust string
literals in the generated workflow source. Normal execution checks provider declarations, attaches compiler-proved
output types, binds fixed plans, and uses generated node calls to print selected outputs as JSON. It does not require the definition, lock, plugin sources, or
Cargo at runtime. The embedded manifest contains a date-versioned JSON graph record with workflow identity,
node IDs/kinds, named data/control edges, and execution order. Loop-capable runners use description version
`2026-09-29` and also describe each nested body's path and local graph. The record excludes configuration and business
values. Edge names identify connected ports; the complete list of dynamic or unconnected ports is unavailable in this record.

The generated Cargo build prepares the selected providers once to produce immutable execution layouts and a versioned
workflow manifest containing original definition resources and a read-only inspection descriptor. The descriptor contains
the actual observation graph, workflow identity, execution mode, and prepared input schema, not compiler IR or execution layouts.
Both artifacts use the same validated preparation,
including configured input types and conditional stdin requirements. The manifest is generated before linking during
the existing runner build; it does not require a second compilation. Its wire format is documented in
[observability](observability.md#embedded-manifest-format). The generated-project layout version is `2026-11-18`;
explicit build directories owned by an older layout must be recreated at a compatible location.
The runner links the manifest into a dedicated ELF or Mach-O section and needs no manifest sidecar after installation.
Runtime helpers read graph and interface views from the descriptor; generated runners use them for observation and inspection.
TUI preflight reads the section directly without constructing providers. Missing or corrupt manifests and unsupported
executable formats are rejected without launching an inspection process; older runners must be recompiled.
The standalone runner has no normal dependency on `mf-compiler`. Startup does not parse a compiled graph, infer types,
partition execution domains, or derive child interfaces. Generated Rust contains the fixed layouts, contracts, and typed
fast paths; providers are initialized once and checked structurally against their build-time declarations.
Normal execution compares freshly prepared startup declarations with the inspection descriptor before dispatch.
Changes to input identities, types, required flags, or stdin conditions fail with node/port/resource context.
Runtime initialization failures and interface drift are reported at startup, before business execution or source consumption.

The runner exports workflow spans and lifecycle events over OTLP/HTTP protobuf when a collector endpoint is configured:

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 ./flow
```

`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` and `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` can select signal-specific URLs. A signal
without its own URL uses `OTEL_EXPORTER_OTLP_ENDPOINT` when present; otherwise that signal opens no export connection.
The standard `OTEL_EXPORTER_OTLP_HEADERS` and signal-specific header variables are handled by the OTel exporter. The
runner uses HTTP protobuf even when an inherited protocol variable requests another transport. `MF_RUN_ID` may supply a
canonical lowercase UUID v4; otherwise each observed invocation generates one.

Without an endpoint, normal execution opens no telemetry connection. The runner buffers up to 1,024 records per signal,
uses a 100 ms batch delay with batches of up to 128, and applies a two-second HTTP timeout. On handled success or failure,
each provider gets a two-second shutdown deadline. Export failures are reported on stderr while workflow output and exit
status follow the workflow result. Existing compiled binaries must be rebuilt to gain embedded manifest and export support.
Rebuild without `--locked` once to refresh an older adjacent Flow lock for the new support dependencies.

## Repository development

The `development-support` Cargo feature uses support crates from this checkout by default. Set `MF_DEV_SUPPORT_ROOT` only to override the crates directory:

```sh
nix develop
output_dir=$(mktemp -d)
cargo run -p mf-cli --features development-support -- \
  compile examples/hello-workflow.json --output "$output_dir/hello-workflow"
"$output_dir/hello-workflow"

cargo run -p mf-cli --features development-support -- \
  compile examples/cel-scalar.json --output "$output_dir/cel-scalar"
"$output_dir/cel-scalar"

cargo run -p mf-cli --features development-support -- \
  compile examples/cel-list.json --output "$output_dir/cel-list"
"$output_dir/cel-list"

cargo run -p mf-cli --features development-support -- \
  compile examples/loop.json --output "$output_dir/loop"
"$output_dir/loop"
```

Normal release builds ignore this environment variable. The hello example declares a local `mfn-core`
dependency. Both CEL examples also declare a local `mfn-code` dependency for `builtin.code`; they
produce `{"doubled":42}` and `{"doubled":[2,4]}` respectively. The Loop example declares `mfn-core`
for its Loop declaration and initial constant, and `mfn-code` for its body transformation; it produces
`{"count":3}`. A portable Flow should declare available registry or Git packages instead.

The terminal and multi-turn LLM examples declare `mfn-llm` and require a configured model and execution-time
credentials; their build validation performs no provider request. See
[terminal conversations](workflows.md#llm-configuration-and-conversation-values).

The DeepSeek examples declare `mfn-deepseek` and read `DEEPSEEK_API_KEY` only during execution. Compile them
without credentials, then supply a query or URL override through the parameter-driven startup interface:

```sh
mf compile examples/deepseek-search.json --output ./deepseek-search
./deepseek-search --params.query 'DeepSeek Search API documentation'
mf compile examples/deepseek-fetch.json --output ./deepseek-fetch
./deepseek-fetch --params.url 'https://api-docs.deepseek.com/zh-cn/guides/search'
```

Both examples default to `https://api.deepseek.com`; override `params.base_url` for a compatible endpoint.
See [DeepSeek web search and fetch](workflows.md#deepseek-web-search-and-fetch).

## Build failures

Diagnostics identify the failed stage: input parsing, graph validation, dependency resolution, runtime compatibility, compilation, lock persistence, or installation. Cargo diagnostics remain visible. Failures after project creation report its retained location for inspection, including `Cargo.toml`, the build-only `workflow-plan.rs`, captured definition resources, generated source, and build artifacts.

A failed build never replaces an existing executable. If editing a constant introduces a known type
conflict, build validation reports the source and target ports, their types, and a nested JSON
Pointer path where applicable. The previous executable and dependency lock remain intact. Cargo tracks the generated build inputs; changed definitions or providers must pass build validation
before installation. A lock persistence failure prevents installation. If installation fails after an unlocked
build persists its dependency lock, the error states that the lock was updated.

Building third-party Rust code executes build scripts, procedural macros, and configuration factories with the user's
permissions. Factories should limit themselves to configuration validation and construction; external I/O belongs in
`TaskNode::execute` or `StreamNode::execute`. This is a native build process, not an untrusted-code sandbox.

## Reuse build directories

By default, builds reuse an application-owned directory under the platform's user cache root (`~/Library/Caches` on macOS, `$XDG_CACHE_HOME` or `~/.cache` on Linux, and `%LOCALAPPDATA%` on Windows). Its identity includes the canonical Flow path, CLI version, and generated-project layout. Changing only the output destination does not select another directory.

To control its location, including a reusable temporary directory:

```sh
mf compile flow.json --output ./flow --build-dir /tmp/order-build
mf compile flow.json --output ./flow --build-dir /tmp/order-build --locked
```

The CLI reports whether it created or reused the directory. It retains the generated Cargo project and `target` artifacts after success and failure. Identical generated files keep their modification times. Cargo decides which artifacts remain fresh; each invocation still runs validation before installation. Graph, configuration, dependency, feature, local source, and compiler changes are checked on every build.

An explicit directory must be absent, empty, or owned by the same Flow and compatible CLI/layout version. Concurrent use
reports a retry diagnostic. Definitions, dependency locks, and final output paths cannot be inside the managed
directory. Generated `src` and `target` directories must not be symbolic links. Cached generated files and working locks
are materialized independently of symbolic links or Unix hard links before reuse. Do not edit generated files as project
inputs; the next build resynchronizes them from the Flow.

Retained directories contain embedded configuration and diagnostics and are created with user-private permissions. To reclaim space, delete an inactive build directory using its reported path; never remove a directory while a build is running. A later invocation recreates it from the definition and lock. Automatic eviction and sharing compiled targets across different Flows are not provided.

## Runner help

Newly compiled runners expose their embedded input schema through `--help` or `-h`:

```sh
./flow --help
./flow --node transform --help
```

Help lists qualified input names, types, required flags, JSON transports, and verbosity options. With
`--node`, it shows only the selected task's inputs. Help writes to stdout and exits successfully without
constructing providers, reading input/context files, or executing nodes. CLI syntax errors write to stderr
and exit with status 2; input, context, and execution validation errors remain failures.

`mf run ./flow --help` (or `-h`) combines CLI help with workflow help generated from the existing
embedded `input_schema`. It reads the binary without executing it, preparing providers, reading
input files, or entering TUI/chat mode; executable permission and a terminal are not required.
Both Linux ELF64 and macOS Mach-O64 runners can be inspected.
The native runner's Task target list comes from separate execution metadata and is omitted from
this schema-based help. `mf run --help` shows only CLI help.

Put help before runner arguments. Once a runner argument starts, the remaining arguments belong to
the runner: `mf run ./flow --node transform --help` launches the runner to display its node help.
An explicit separator, such as `mf run ./flow -- --help`, also forwards arguments directly and shows
only runner help. Missing, invalid, or unsupported manifests produce a diagnostic and a nonzero
exit status.

JSON and file transports also accept inline values, such as `--inputs='{"read.path":"data.txt"}'` and
`--inputs-file=parameters.json`. A named string value starting with `--` must use inline syntax, such as
`--read.path=--literal`; short-option-looking values such as `-v` remain literal when following a named input.

## Native incremental output

Finite workflows return one final JSON object. Streaming workflows use the existing JSON-lines output:
each line contains the selected outputs for one completed message. Select a combined node's incremental
and terminal ports through the ordinary `outputs` list. Selecting or connecting an incremental port
automatically selects streaming execution at compile time; terminal-only graphs remain finite.

```sh
./flow --count.count 2
```

A counting workflow can produce:

```json
{"increment":0}
{"increment":1}
{"total":2}
```

Records remain ordered within each message domain. Different domains can interleave, so a terminal record
can arrive before all incremental records drain. Consumers must read to EOF and check successful process
completion before settling the workflow. Isolated Task targets retain one terminal JSON result.

The manifest uses the ordinary workflow definition and startup interface. Native delivery uses the
existing pending-message limits, cancellation, and acknowledgment.
JSON-lines capture validates unique keys and preserves typed decode failures without treating a prefix
as a successful final result.

The compiler emits fixed input-binding functions, named Task-domain functions, emitter channel bindings,
and output-selection functions for each graph. The runner executes these entry points without interpreting
message-ownership or selected-output tables. Ownership analysis is consumed directly while constructing
the executable program. Runtime state retains no ownership object or descriptive wiring tables. Queue
capacity, acknowledgment, cancellation, and backpressure remain shared mechanics.

## Streaming runners

Schema `2026-10-03` and later infer streaming execution from resolved node contracts and port usage.
`execution` contains only optional resource limits. Execution metadata is resolved after provider loading;
hosts observing a built runner must use its compiled manifest rather than a structural `plan_definition`
result. Sources are explicit nodes. The repository
example declares `builtin.readline` with string output `line`:

```sh
nix develop --command cargo run -p mf-cli --features development-support -- \
  compile examples/stream-batch.json --output target/stream-batch
printf '1\n2\n3\n4\n5\n' > target/stream-input.txt
nix develop --command cargo run -p mf-cli --features development-support -- \
  run ./target/stream-batch --feed.path target/stream-input.txt
```

The result is one object per batch, such as `{"batch":[1,2,3]}` followed by `{"batch":[4,5]}`.
Results are written as they become available. Readline
preserves blank lines and whitespace, accepts LF/CRLF and a final unterminated line, and rejects invalid UTF-8
with a line number. It does not interpret text as JSON. EOF closes only that source.

Autonomous sources do not need business stdin. For an initial file-reading node exposing `path`, pass startup values:

```sh
./read-workflow --read.path /data/lines.txt
./read-workflow --inputs-file ./parameters.json
```

Named inputs use `--node.port VALUE` or `--node.port=VALUE`. Strings accept plain text; other types accept
JSON values. JSON transport options cannot be combined with named inputs. Parameter files use flat qualified
keys, such as `{"read.path":"/data/lines.txt"}`. All required values and types are validated before node execution. JSON argument transport is limited to 1 MiB and rejects duplicate
keys. Parameter files are ordinary JSON documents. The embedded manifest exposes the configured parameter schema
and input resource requirements with the workflow identity. Inspection reads executable metadata without preparing
providers, reading source data, or initializing telemetry.

Streaming execution reserves business stdout before plugin construction and routes plugin stdout to
stderr. Private descriptors are not inherited by plugin subprocesses. Slow output backpressures production;
a broken output pipe fails execution and interrupts runtime-owned input waits. The final result must be
acknowledged before successful completion. Complete earlier output lines remain effective on failure.

New graph descriptions use version `2026-10-03` and explicitly declare execution mode, lifecycle protocol, and
interface inspection. Both ordinary and `--no-telemetry` builds retain one-build validation and installation.
Use `mf run ./workflow --tui --inputs-file ./parameters.json` to observe autonomous streams.
The TUI keeps the keyboard and gives the runner null stdin. Both standalone and supervised runners
reject active workflow stdin requirements. Supply a readline `path`; only an embedding host can
explicitly supply `TextInput` instead.

### Migrate an older streaming definition

Update the version, remove `execution.input_type`, and declare a source node. For text sources use
`builtin.readline` with a file path and connect its `line` output wherever the former synthetic source was referenced.
Parse text explicitly downstream when typed values are needed. Application-specific producers use ordinary
StreamNode implementations. Initial producers receive their requirements through workflow parameters.
The old input mechanism and its dedicated validation rules are removed; fields and graph endpoints follow
the normal schema and graph rules.

## Execute an isolated task

The embedded inspection descriptor includes `node_targets` from the same validated provider preparation.
Each public target describes resolved port types, external context references, stdin conditions, and a finite operation.
Generated Rust maps target IDs to fixed node indices; those indices are not serialized or exposed by inspection.
`NodeTarget::bind_flow` and `NodeTarget::bind_stream` bind a top-level task to that frozen contract and reject
contract drift before business execution. Type inference follows the original graph at build time, including forwarding output types.

Isolated task support reuses whole-plan preparation. An unrelated provider factory can still fail during
initialization and prevent selection from running; preparation does not call business methods or consume
source data. Producers and Event executors are recorded for accurate unsupported-target diagnostics and
cannot be bound as isolated tasks. Recompile existing executables to obtain `--node` support.

The isolated runner invocation contract uses the selected task's qualified inputs:

```sh
./flow --node transform --transform.amount 21
./flow --node=transform --inputs '{"transform.amount":"21"}'
./flow --node transform --inputs-file inputs.json
./flow --node route --context-file context.json
./flow -vv --node transform --transform.amount 21
```

`--node` identifies one exact top-level Task. Named values follow ordinary string/JSON rules; use inline
syntax for a string starting with `--`. Named inputs cannot mix with JSON input transport. Required inputs
of other roots are neither required nor accepted, and optional omissions remain absent. The selected
contract is independent of definition-schema startup promotion.

Verbosity flags retain their ordinary diagnostic levels for selected execution. Lifecycle records describe
the finite selected operation and remain on stderr, including in runners compiled with `--no-telemetry`.

Context documents are flat objects keyed by the target's declared external reference IDs, such as
`{"source.value":{"count":42}}`. Supply either `--context JSON` or `--context-file PATH`, only with selection.
Every declared reference must be supplied; unrelated keys and duplicate keys are rejected. Values are
checked against the original graph's referenced output types. Null is a value, not a skipped-output marker.
Context files resolve from the invocation directory, must be regular files, and are read once with a
bounded reader. Each port/context transport and their combined canonical JSON payload must fit within
1 MiB. Context values do not execute their producers or change the target's compiled types.

A selected invocation returns one JSON object keyed by all produced output port names, independently of
workflow output aliases. Explicitly skipped ports are omitted and null values remain present. Provider
construction and execution diagnostics are routed to stderr; stdout contains only the finite result.
Failure returns a nonzero status without a successful result object. This finite behavior also applies
when the selected Task belongs to a stream flow: other producers, Event callbacks, and timers do not start.

For the repository CEL example:

```sh
mf compile examples/cel-scalar.json --output ./flow
./flow --node transform --transform.amount 30
```

The selected result is `{"doubled":60}`. A selected Loop or Iteration runs its complete prepared body,
including its usual limits, exit behavior, worker bounds, and error policy. Producer and Event selection,
body-local nodes, synthetic scope controls, and `mf run --tui --node` are not supported in this phase.
Direct manifest inspection continues to describe whole-flow startup and observation; target selection does
not expand the manifest interface. See [isolated observations](observability.md#isolated-task-observations)
for selected-operation identity, counts, and opt-in snapshots.

## Actor distribution mode

In addition to the default single-binary `--mode static` compilation, `mf compile` supports `--mode actor` on Linux
and macOS to accelerate workflow iteration and share warm node runtimes across workflows:

```sh
mf compile examples/cel-scalar.json --output ./cel-scalar --mode actor
./cel-scalar

mf compile examples/cel-scalar.json --output ./cel-scalar --mode actor --bundle-actors
mf actor list
mf actor clean
```

In `--mode actor`:

- `mfn-core` (including `loop.run`, `iteration.run`, `workflow.call`, and `builtin.readline`) stays inlined inside a
  lightweight Thin Runner executable whose Cargo dependencies are fixed and shared across all Actor-mode workflows.
- Every other node provider crate (`mfn-code`, `mfn-llm`, `mfn-coding`, `mfn-deepseek`, `mfn-server`, and third-party
  crates) is compiled once per dependency fingerprint into a reusable Node Actor binary.
- Cache locations automatically separate local development crates from shared remote dependencies (with no special CLI build required):
  - Local `path` node dependencies cache under the enclosing Cargo workspace's `target/mf-actors/`, and workflows inside a Cargo project cache their shared Thin Runner under `target/mf-thin-runner/` (Git-ignored and cleaned by `cargo clean`).
  - Remote registry/git node dependencies share the user cache directory (`~/Library/Caches/miniflow/actors` on macOS or `$XDG_CACHE_HOME/miniflow/actors` on Linux) across all projects; standalone workflows outside any Cargo project also cache their Thin Runner under the user cache directory.
  - `mf actor list` and `mf actor clean` inspect or clean both the current Cargo project's `[local]` cache and the `[global]` user cache.
  - `MF_ACTOR_CACHE_DIR` and `MF_THIN_RUNNER_CACHE_DIR` override either default.
- When run directly (`./flow` or `mf run ./flow`), the Thin Runner resolves each required Node Actor binary from
  `MF_ACTOR_DIR`, an adjacent `./<flow>.actors/` bundle directory (populated by `--bundle-actors`), or the local actor
  cache, spawns private Unix-socket actor processes, and shuts them down cleanly on exit or signal.
- When hosted by `mf serve` (including dynamic `POST /api/v1/flows/compile` with `"mode": "actor"` or
  `mf serve --default-compile-mode actor`), the server's `ActorHub` keeps required Node Actors resident across runs
  and flows and restarts them automatically on failure.
- Custom out-of-process `SubgraphNode` / `WithFlowBindings` providers and external `stdin`-owning nodes remain
  exclusive to `--mode static`.
