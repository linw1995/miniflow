---
name: new-node
description: >-
  Guide for designing, implementing, registering, and testing Miniflow workflow nodes
  (both built-in crates and external provider crates). Use when creating a new Miniflow
  node, adding a node to an existing provider crate, or reviewing and hardening a node's
  cancellation responsiveness, typed port contracts, configuration templates, or error handling.
---

# Developing Miniflow Nodes

Use this guide when adding a new node or hardening an existing node in a Miniflow provider crate (built-in `crates/builtin-nodes/*` or an external provider crate).

Read [references/patterns.md](references/patterns.md) for copy-paste-ready Rust templates covering typed tasks, cancellable long-lived stream producers, combined task-stream nodes, subprocess isolation, and cancellation tests.

## 1. Choose the Right Execution Model

Pick the narrowest trait that matches the node's lifecycle:

| Need | Trait & Constructor | Ownership & Constraints |
| --- | --- | --- |
| Single input -> single output (default) | `TypedTaskNode` + `PreparedNode::typed_task` | `Send + Sync`, `&self`; works in finite, streaming, Loop, and Iteration flows |
| Single invocation with live incremental emissions + final result | `TypedTaskStreamNode` + `PreparedNode::typed_task_stream` | `Send + Sync`, `&self`; check `emitter.is_connected()` before expensive delta construction |
| Long-lived or multi-emission producer (watchers, line readers, subscriptions) | `TypedStreamNode` + `PreparedNode::typed_stream` | `Send` only, `&mut self`, dedicated worker thread; rejected in synchronous flows, Loop bodies, and Iteration bodies |
| Stateful event / timer / upstream-close operator | `TypedEventNode` + `PreparedNode::typed_event` | `Send` only, `&mut self`; uses monotonic `EventContext.now` and `TimerUpdate` |
| Config-dependent port names (e.g., expression evaluators) | `TaskNode` / `TaskStreamNode` / `StreamNode` / `EventNode` + `NodePortContract` | Only use dynamic traits when port names cannot be known statically |
| Container executing child Flow definitions | `SubgraphNode` + `NodeFactory::Subgraph` + `PreparedNode::subgraph` | Declare `SubgraphScope` (`Loop`, `Iteration`, `Host`, or `None`) |

Keep unrelated heavy dependencies in separate provider crates so workflows only link the dependencies they select.

## 2. Keep Factories Pure (Zero I/O at Build Time)

Factories execute during `mf compile` validation **and** at runtime startup.

- **No side effects in factories**: Never read credentials, environment variables, Keychains, files, or sockets inside a factory. Defer all I/O and credential lookups to `execute` / `on_event`.
- **Deterministic reflected contracts**: Port declarations and `NodeMetadata.stdin` must depend only on fixed configuration, never environment variables or process state. Compiled runners freeze this interface in their manifest and verify it before dispatch.
- **Strict config deserialization**: Use `mf_runtime::deserialize_config` with `#[serde(deny_unknown_fields)]` (or explicit field allow-lists) and validate static invariants during preparation.
- **Do not duplicate ports on typed nodes**: When calling `PreparedNode::typed_task`, `typed_task_stream`, `typed_stream`, or `typed_event`, pass empty `NodePorts::default()` in `NodeMetadata` (you may still populate `output_derivations`, `context_references`, and `stdin`). Hand-writing ports alongside a typed constructor fails with `ConflictingInputDeclarations` / `ConflictingOutputDeclarations`.
- **Register with `inventory::submit!`**: Submit a `NodeRegistration { kind, factory: NodeFactory::Plain(prepare_fn) }` using a unique namespaced kind (e.g., `vendor.action` or `builtin.<pkg>.<action>`). Remember that every plugin crate and the host must resolve the exact same `mf-runtime` version/source.

## 3. Design Typed Ports and Value Codecs

Derive `mf_runtime::NodeValue` on owned input, output, and emission structs (and `mf_runtime::NodeEnum` on closed string or internally tagged enums).

Understand the exact wire semantics of each Rust field type:

| Rust Field Type | Required? | `null` Allowed? | Notes |
| --- | --- | --- | --- |
| `T` | Yes | No (except `ValueRef`) | Rejects missing binding and explicit `null` |
| `Option<T>` | No | No (except `Option<ValueRef>`) | Omission -> `None`; explicit `null` is rejected |
| `Nullable<T>` | Yes | Yes | `Nullable::Null` or `Nullable::Value(T)` |
| `Option<Nullable<T>>` | No | Yes | Distinguishes missing (`None`), `null` (`Some(Nullable::Null)`), and value |
| `#[value(default)]` / `#[value(default = "fn")]` | No | No | Applies default only when binding is omitted |
| `Shared<T>` | Yes | Per `T` | Validates wire descriptor without allocating `T`; inspect `value()` limits before `decode()` |
| `ValueRef` | Yes | Yes | Shared immutable handle; clone/move without re-serializing |

Additional port rules:

- Use `FlowValue` for callable inputs/outputs, never raw `serde_json::Value` or string names.
- Use `mf_runtime::decode_unique_json` at external JSON byte boundaries to reject duplicate keys before typed decoding.
- For optional outputs you intentionally skip, insert the **local** port name into `TypedNodeResult.skipped`. Never skip a required output or both produce and skip the same port.
- Use `#[value(rename = "...")]` when a wire port name contains punctuation or differs from the Rust field name.

## 4. Implement Cooperative Cancellation and Graceful Shutdown

Standalone runners translate `SIGINT` and `SIGTERM` into `StreamCancellation::cancel` (`RunnerSignals`). Supervisors (`mf serve`, `mf-tui`) give a cancelled runner **`INTERRUPT_TIMEOUT` (2 seconds)** to exit before escalating to **`SIGKILL` (`signal 9`)**.

**The #1 failure mode in long-running nodes**: checking `cancel.failure().is_none()` only *before* a long synchronous blocking call (for example, a 60-second IMAP IDLE, HTTP read, or `thread::sleep`). If the thread stays blocked inside I/O, cancellation cannot run until the timeout expires, guaranteeing a `SIGKILL` on every server restart or reload.

Follow these rules so every node unwinds well inside the 2-second budget (target `< 250ms`):

1. **Async I/O (preferred for network, HTTP, TLS, timers)**:
   - For Tokio-backed clients (`reqwest`, `tokio::net`, async IMAP/DB clients), enable `mf-runtime` with `features = ["tokio"]` in your node crate's `Cargo.toml`. Through Cargo feature unification, `mf-runtime` lazily provides a shared Tokio runtime (`enable_all()` reactor + timers), so your node calls `context.execute_future(future, deadline)` directly with **no custom runtime or `bind()` boilerplate**.
   - `context.execute_future(future, deadline)` checks cancellation and deadlines before polling, races `cancellation.cancelled()` during polling, and drops the future immediately on cancellation.
   - Call `context.check_future_limits(deadline)` between synchronous setup and post-processing phases. Do not invoke `execute_future` from inside an already-entered Tokio runtime thread.
   - Only if your crate intentionally avoids enabling `mf-runtime/tokio` (relying on `mf-runtime/async`'s reactor-free portable executor) while still driving a Tokio-based client do you need a crate-local reactor `bind(...)` adapter (see [references/patterns.md](references/patterns.md)).
2. **Synchronous blocking I/O (when an async client is unavailable)**:
   - Never call an unbounded or multi-second blocking read/wait while ignoring cancellation.
   - Either slice socket/wait timeouts to short intervals (e.g., `100ms`–`500ms`) and re-check `context.cancellation().failure()` on every slice, **or** register a wakeup (`cancel.register(waker)`) / interruptible pipe/socket shutdown to break out of the blocking wait immediately when cancelled.
   - Close or drop network sessions cleanly instead of looping into a reconnect attempt after `cancel.failure().is_some()`.
3. **Subprocesses**:
   - Spawn children in their own process group (`process_group(0)`), use non-blocking pipes, poll exit status + `context.cancellation().failure()` every `5ms`–`50ms`, and terminate the entire process group (`SIGKILL`) + `wait()` on cancel, timeout, or `Drop` so no descendant leaks or holds pipes open.
4. **Stream producers (`TypedStreamNode`)**:
   - Always propagate `emit(...)?` errors immediately. Backpressure waits automatically wake with an error when the workflow is cancelled or the downstream drops.
   - Check `cancel.failure()` before starting each cycle, before reconnecting, and before committing durable state.
5. **Preserve transactional & error boundaries on cancel**:
   - Never swallow cancellation into a `capture_errors: true` business error object; cancellation must abort the invocation without publishing a synthetic result.
   - Never advance durable checkpoints or cursors after a cancelled or failed batch.

## 5. Handle Configuration Templates and Secrets Safely

- For execution-time config fields (`${node.output}`, `${%portal.key}`), parse each field with `mf_runtime::ConfigTemplate::parse`, validate `template.literal()` at prepare time, and register all `template.references(field)` in `NodeMetadata.context_references`.
- Never allow literal credentials in secret config fields: require either a literal `*_env` variable name or a runtime template reference (non-empty `template.references(field)`), and convert resolved secrets with `.into_secret()`.
- Keep ports, execution kinds, and output derivations independent of templates.
- When deriving outputs from secret inputs or resolving secret templates, retain the `ValueRef` or call `.into_secret()` so telemetry and redaction preserve sensitivity (owned decoding into `String` strips secret metadata).

## 6. Error Handling and Crate Boundaries

- Derive crate-local error enums with `snafu::Snafu`:
  - Attach context with `.context(...)` / `.with_context(...)` instead of manual `map_err` closures.
  - Use `#[snafu(transparent)]` for pass-through variants that add no context.
  - Use `ensure!` for invariants, `.fail()` for immediate errors, and `.build()` when constructing an error value directly.
- Preserve typed error chains when converting into `NodeBuildError` / `NodeExecutionError` via `Box::<dyn std::error::Error + Send + Sync>::from(err).into()`. Never stringify an error just to wrap it.
- Keep node-specific error types inside the node crate; export `*_KIND` constants, input/output structs, and `prepare_*` functions from the crate root.

## 7. Verification Checklist

Before finishing a new or updated node, verify all of the following:

- [ ] **Factory tests**: Rejects unknown config fields, rejects invalid literals/credentials without performing I/O, and records `context_references` for templates.
- [ ] **Port contract tests**: Verifies required, optional, `Nullable`, defaulted, and invalid input types produce expected `InputDecode` / `OutputEncode` errors.
- [ ] **Local execution tests**: Uses local in-process mocks or loopback fixtures rather than live external services.
- [ ] **Pre-cancelled test**: Calling `execute` with an already-cancelled `ExecutionContext` exits immediately without starting I/O.
- [ ] **Mid-flight cancellation test**: Triggering `cancellation.cancel(...)` from another thread while the node is blocked/waiting returns within `< 500ms` (well under the 2-second `INTERRUPT_TIMEOUT`) and leaks no child processes or threads.
- [ ] **Workspace checks** (inside `miniflow`): Run `nix develop --command cargo nextest run -p <crate>` and `nix develop --command prek -a`.
