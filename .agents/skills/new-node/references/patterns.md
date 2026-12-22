# Miniflow Node Implementation Patterns

Reference snippets for common Miniflow node patterns using `mf-runtime` and `snafu`.

## 1. Typed Task Node with `Snafu`, `ConfigTemplate`, and `execute_future`

For Tokio-backed I/O clients (`reqwest`, `tokio::net`, async protocol clients), enable `mf-runtime`'s `tokio` feature in `Cargo.toml` so `context.execute_future(...)` automatically runs on the workflow's shared Tokio runtime with no extra boilerplate:

```toml
[dependencies]
mf-runtime = { version = "0.1", features = ["tokio"] }
```

```rust
use mf_runtime::{
    ConfigTemplate, ContextReference, ExecutionContext, FutureExecutionError, Inputs,
    NodeBuildError, NodeExecutionError, NodeFactory, NodeInputs, NodeMetadata, NodeRegistration,
    NodeValue, PreparedNode, Shared, TypedNodeResult, TypedTaskNode, deserialize_config,
};
use serde_json::Value;
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::{
    collections::BTreeMap,
    error::Error,
    time::{Duration, Instant},
};

pub const FETCH_KIND: &str = "vendor.fetch";

#[derive(Debug, Snafu)]
pub enum FetchConfigError {
    #[snafu(display("configuration `{field}` requires {requirement}"))]
    InvalidConfig {
        field: String,
        requirement: &'static str,
    },
    #[snafu(display("configuration `{field}`: {source}"))]
    Template {
        field: String,
        source: mf_runtime::ConfigTemplateError,
    },
    #[snafu(display("invalid configuration: {source}"))]
    Decode { source: mf_runtime::InputDecodeError },
    #[snafu(display("configuration `{field}` has an incompatible type: {source}"))]
    ConfigType {
        field: String,
        source: mf_runtime::TypeMismatch,
    },
}

impl From<FetchConfigError> for NodeBuildError {
    fn from(source: FetchConfigError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

#[derive(Debug, Snafu)]
pub enum FetchExecutionError {
    #[snafu(transparent)]
    Config { source: FetchConfigError },
    #[snafu(transparent)]
    Future { source: FutureExecutionError },
    #[snafu(display("request failed: {source}"))]
    Io { source: std::io::Error },
}

impl From<FetchExecutionError> for NodeExecutionError {
    fn from(source: FetchExecutionError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

#[derive(NodeInputs)]
struct Config {
    endpoint: String,
    token: Option<Shared<String>>,
    timeout_ms: u64,
}

#[derive(NodeValue)]
pub struct FetchInputs {
    pub path: String,
}

#[derive(NodeValue)]
pub struct FetchOutputs {
    pub body: String,
}

struct PreparedConfig {
    fields: BTreeMap<String, ConfigTemplate>,
}

impl PreparedConfig {
    fn parse(value: Value) -> Result<Self, NodeBuildError> {
        let mut raw: BTreeMap<String, Value> = deserialize_config(value)?;
        raw.entry("timeout_ms".into())
            .or_insert_with(|| Value::from(10_000_u64));
        let ports = <Config as NodeInputs>::ports();
        let mut fields = BTreeMap::new();
        for (field, value) in raw {
            let port = ports
                .iter()
                .find(|p| p.name == field)
                .context(InvalidConfigSnafu {
                    field: &field,
                    requirement: "a supported configuration field",
                })?;
            let template =
                ConfigTemplate::parse(value).context(TemplateSnafu { field: &field })?;
            if field == "token" {
                ensure!(
                    !template.references(&field).is_empty(),
                    InvalidConfigSnafu {
                        field: &field,
                        requirement: "a runtime template instead of a literal credential",
                    }
                );
            }
            if let Some(literal) = template.literal() {
                port.value_type
                    .validate_shared(literal)
                    .context(ConfigTypeSnafu { field: &field })?;
            }
            fields.insert(field, template);
        }
        Ok(Self { fields })
    }

    fn references(&self) -> Vec<ContextReference> {
        self.fields
            .iter()
            .flat_map(|(field, tpl)| tpl.references(field))
            .collect()
    }

    fn resolve(&self, context: &ExecutionContext) -> Result<Config, FetchConfigError> {
        let mut resolved = Inputs::new();
        for (field, tpl) in &self.fields {
            let value = tpl.resolve(context).context(TemplateSnafu { field })?;
            let value = if field == "token" {
                value.into_secret()
            } else {
                value
            };
            resolved.insert(field.clone(), value);
        }
        <Config as NodeInputs>::from_inputs(resolved).context(DecodeSnafu)
    }
}

struct FetchNode {
    config: PreparedConfig,
}

impl FetchNode {
    fn run(
        &self,
        input: FetchInputs,
        context: &mut ExecutionContext,
    ) -> Result<FetchOutputs, FetchExecutionError> {
        let config = self.config.resolve(context)?;
        let deadline = Instant::now() + Duration::from_millis(config.timeout_ms);
        context.check_future_limits(Some(deadline))?;

        let body = context
            .execute_future(do_async_fetch(config.endpoint, input.path), Some(deadline))?
            .context(IoSnafu)?;

        Ok(FetchOutputs { body })
    }
}

impl TypedTaskNode for FetchNode {
    type Input = FetchInputs;
    type Output = FetchOutputs;

    fn execute(
        &self,
        input: FetchInputs,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<FetchOutputs>, NodeExecutionError> {
        Ok(self.run(input, context)?.into())
    }
}

pub fn prepare_fetch(config: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(config)?;
    let mut metadata = NodeMetadata::default();
    metadata.context_references = config.references();
    PreparedNode::typed_task(FetchNode { config }, metadata)
}

inventory::submit! {
    NodeRegistration {
        kind: FETCH_KIND,
        factory: NodeFactory::Plain(prepare_fetch),
    }
}
```

## 2. Long-Lived `TypedStreamNode` with Prompt Cancellation

Never block for 30–60 seconds inside a synchronous read/IDLE call without observing `context.cancellation()`.

### Option A: Async watcher driven via `execute_future` (recommended)

With `mf-runtime`'s `tokio` feature enabled, `context.execute_future` drives the Tokio I/O future directly, races `cancellation.cancelled()` automatically, and drops the pending I/O future immediately when `SIGINT` / `SIGTERM` arrives:

```rust
impl TypedStreamNode for AsyncWatcher {
    type Input = WatchInput;
    type Output = WatchTick;

    fn execute(
        &mut self,
        _input: WatchInput,
        context: &mut ExecutionContext,
        emit: &mut dyn FnMut(TypedNodeResult<WatchTick>) -> Result<(), NodeExecutionError>,
    ) -> Result<(), NodeExecutionError> {
        let cancel = context.cancellation();
        let mut sequence = 0u64;
        while cancel.failure().is_none() {
            emit(WatchTick { sequence }.into())?;
            sequence = sequence.saturating_add(1);

            let deadline = Some(Instant::now() + Duration::from_secs(60));
            match context.execute_future(self.wait_for_event(), deadline) {
                Ok(Ok(_event)) => continue,
                Ok(Err(_transient)) => {
                    // Reconnect only if not cancelled.
                    if cancel.failure().is_some() {
                        break;
                    }
                    self.reset_connection();
                }
                Err(FutureExecutionError::DeadlineExceeded) => continue,
                Err(FutureExecutionError::Cancelled { .. }) => break,
                Err(other) => return Err(other.into()),
            }
        }
        Ok(())
    }
}
```

### Option B: Synchronous blocking library with bounded wait slices

If the underlying protocol library is strictly synchronous (for example a blocking IMAP or socket crate), cap each blocking wait slice to `100ms`–`500ms` so the loop exits well within the 2-second supervisor `INTERRUPT_TIMEOUT` (or interrupt the underlying fd via `cancel.register(waker)`):

```rust
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(250);
const RESCAN_INTERVAL: Duration = Duration::from_secs(300);

fn wait_cancellable(
    session: &mut SyncSession,
    cancel: &mf_runtime::StreamCancellation,
    budget: Duration,
) -> std::io::Result<WaitResult> {
    let deadline = Instant::now() + budget;
    loop {
        if cancel.failure().is_some() {
            return Ok(WaitResult::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(WaitResult::TimedOut);
        }
        let slice = remaining.min(CANCEL_POLL_SLICE);
        if session.wait_for_event(slice)? {
            return Ok(WaitResult::Changed);
        }
    }
}
```

## 3. Combined `TypedTaskStreamNode`

Check `emitter.is_connected()` before constructing incremental payloads, and always return the authoritative terminal output directly rather than reconstructing it from deltas:

```rust
impl TypedTaskStreamNode for ProgressTask {
    type Input = Request;
    type Output = Reply;
    type Emission = Progress;

    fn execute(
        &self,
        input: Request,
        context: &mut ExecutionContext,
        emitter: &mut TypedEmitter<'_, '_, Progress>,
    ) -> Result<TypedNodeResult<Reply>, NodeExecutionError> {
        let cancel = context.cancellation();
        for step in 0..input.steps {
            if let Some(err) = cancel.failure() {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(err).into());
            }
            if emitter.is_connected() {
                emitter.send(Progress { step })?;
            }
        }
        Ok(Reply { completed: input.steps }.into())
    }
}
```

## 4. Subprocess Nodes: Process Groups and Drop Cleanup

- Spawn the child in its own process group (`CommandExt::process_group(0)` on Unix).
- Set `stdout` / `stderr` pipes to non-blocking (`O_NONBLOCK`) and drain incrementally while polling `try_wait()` and `context.cancellation().failure()` every `5ms`–`50ms`.
- Wrap the child in a guard whose `Drop` kills the entire process group (`SIGKILL`) and calls `wait()`, preventing orphan processes from holding pipes open after cancellation or panic.

## 5. Cancellation Unit Test Templates

Test both pre-cancelled execution and mid-flight cancellation responsiveness:

```rust
#[test]
fn pre_cancelled_context_returns_immediately_without_io() {
    let mut ctx = ExecutionContext::default();
    let cancel = mf_runtime::StreamCancellation::default();
    cancel.cancel(
        mf_runtime::StreamExecutionSnafu {
            message: "cancelled before start",
        }
        .build(),
    );
    ctx.set_cancellation(cancel);

    let started = Instant::now();
    let result = node.execute(inputs, &mut ctx);
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[test]
fn mid_flight_cancellation_unwinds_within_shutdown_budget() {
    let mut ctx = ExecutionContext::default();
    let cancel = mf_runtime::StreamCancellation::default();
    ctx.set_cancellation(cancel.clone());

    let trigger = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        trigger.cancel(
            mf_runtime::StreamExecutionSnafu {
                message: "interrupt during wait",
            }
            .build(),
        );
    });

    let started = Instant::now();
    let _ = stream_node.execute(input, &mut ctx, &mut |_| Ok(()));
    handle.join().unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
}
```

## 6. Optional: Driving Tokio Clients Without `mf-runtime/tokio`

Only needed if a crate intentionally enables only `mf-runtime/async` (the reactor-free portable executor) instead of `mf-runtime/tokio`, yet still calls a Tokio-backed client. Enter a lazy crate-local runtime handle inside `poll_fn` instead of calling `runtime.block_on(...)` directly:

```rust
use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::{Arc, LazyLock},
};
use tokio::runtime::{Handle, Runtime};

static RUNTIME: LazyLock<Result<Runtime, Arc<std::io::Error>>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("mfn-vendor")
        .enable_all()
        .build()
        .map_err(Arc::new)
});

pub fn bind<F: Future>(future: F) -> Result<impl Future<Output = F::Output>, Arc<std::io::Error>> {
    let handle = match Handle::try_current() {
        Ok(handle) => handle,
        Err(_) => RUNTIME
            .as_ref()
            .map(|rt| rt.handle().clone())
            .map_err(Arc::clone)?,
    };
    Ok(async move {
        let mut future = pin!(future);
        poll_fn(|cx| {
            let _guard = handle.enter();
            future.as_mut().poll(cx)
        })
        .await
    })
}
```
