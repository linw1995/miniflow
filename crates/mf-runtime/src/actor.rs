//! Wire protocol, metadata contracts, and Unix-socket host/client support for out-of-process Node Actors.

#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod host;
#[cfg(unix)]
pub mod transport;

use crate::{
    BatchInfo, ContextReference, FlushReason, InputBinding, NodeBuildError, NodeExecutionError,
    NodeMetadata, NodePorts, NodeResult, OutputDerivation, PortSpec, StdinRequirement, ValueRef,
    ValueType, callback::WireValues, generated::ExecutorKind,
};
use mf_telemetry::event::LoopSummary;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use snafu::{IntoError, Snafu};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

/// Environment variable carrying an authenticated `ActorHubGrant` from `mf serve` to a Thin Runner.
pub const ACTOR_HUB_ENV: &str = "MF_ACTOR_HUB_V1";
/// Environment variable overriding the directory searched for pre-compiled Node Actor binaries.
pub const ACTOR_DIR_ENV: &str = "MF_ACTOR_DIR";
/// Environment variable carrying the Unix socket path a Node Actor host should bind.
pub const ACTOR_SOCKET_ENV: &str = "MF_ACTOR_SOCKET";

/// Maximum size for Actor control frames (4 MiB).
pub const MAX_ACTOR_CONTROL_FRAME: usize = 4 * 1024 * 1024;
/// Maximum size for Actor payload frames carrying business values (32 MiB).
pub const MAX_ACTOR_DATA_FRAME: usize = 32 * 1024 * 1024;

/// Frozen Actor dependency binding embedded in a Thin Runner's `WorkflowManifest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorBinding {
    pub package: String,
    pub fingerprint: String,
    pub kinds: Vec<String>,
    pub default_binary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub contract_hash: String,
}

/// Authenticated runtime grant passed from `mf serve` `ActorHub` to a hosted Thin Runner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorHubGrant {
    pub parent: u32,
    /// Map from `ActorBinding.fingerprint` to the resident Node Actor's Unix socket path.
    pub sockets: BTreeMap<String, PathBuf>,
}

/// Errors produced by the Actor RPC transport, host, or client.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum ActorError {
    #[snafu(display("actor protocol error: {reason}"))]
    Protocol { reason: String },
    #[snafu(display("actor codec failed: {source}"))]
    Codec { source: serde_json::Error },
    #[snafu(display("actor transport I/O failed: {source}"))]
    Transport { source: std::io::Error },
    #[snafu(display("actor connection closed"))]
    Disconnected,
    #[snafu(display("actor startup failed for `{package}`: {reason}"))]
    Startup { package: String, reason: String },
    #[snafu(display(
        "actor binary not found for `{package}` (fingerprint `{fingerprint}`): {reason}"
    ))]
    BinaryNotFound {
        package: String,
        fingerprint: String,
        reason: String,
    },
    #[snafu(transparent)]
    Callback {
        source: crate::callback::CallbackError,
    },
    #[snafu(transparent)]
    Stream { source: crate::StreamError },
    #[snafu(display("actor remote error ({kind:?}): {message}"))]
    Remote {
        kind: ActorErrorKind,
        message: String,
    },
}

/// Serializable mirror of `generated::ExecutorKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorExecutorKind {
    Task,
    TaskStream,
    Event,
    Stream,
}

impl From<ExecutorKind> for ActorExecutorKind {
    fn from(kind: ExecutorKind) -> Self {
        match kind {
            ExecutorKind::Task => Self::Task,
            ExecutorKind::TaskStream => Self::TaskStream,
            ExecutorKind::Event => Self::Event,
            ExecutorKind::Stream => Self::Stream,
        }
    }
}

impl From<ActorExecutorKind> for ExecutorKind {
    fn from(kind: ActorExecutorKind) -> Self {
        match kind {
            ActorExecutorKind::Task => Self::Task,
            ActorExecutorKind::TaskStream => Self::TaskStream,
            ActorExecutorKind::Event => Self::Event,
            ActorExecutorKind::Stream => Self::Stream,
        }
    }
}

/// Capability entry reported by `Describe` for each node kind registered in a Node Actor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KindCapability {
    pub kind: String,
    pub accepts_subgraphs: bool,
    pub has_flow_bindings: bool,
}

/// Serializable wire form of `NodePorts`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedNodePorts {
    #[serde(default)]
    pub inputs: Vec<PortSpec>,
    #[serde(default)]
    pub outputs: Vec<PortSpec>,
}

impl From<&NodePorts> for SerializedNodePorts {
    fn from(ports: &NodePorts) -> Self {
        Self {
            inputs: ports.inputs.clone(),
            outputs: ports.outputs.clone(),
        }
    }
}

impl From<SerializedNodePorts> for NodePorts {
    fn from(ports: SerializedNodePorts) -> Self {
        Self {
            inputs: ports.inputs,
            outputs: ports.outputs,
        }
    }
}

/// Serializable wire form of `OutputDerivation`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SerializedOutputDerivation {
    KnownType {
        output: String,
        value_type: ValueType,
    },
    Literal {
        output: String,
        value: Value,
        #[serde(default)]
        secret: bool,
    },
    ForwardInput {
        output: String,
        input: String,
    },
    CollectInput {
        output: String,
        input: String,
    },
}

impl SerializedOutputDerivation {
    pub fn from_runtime(derivation: &OutputDerivation) -> Result<Self, ActorError> {
        Ok(match derivation {
            OutputDerivation::KnownType { output, value_type } => Self::KnownType {
                output: output.clone(),
                value_type: value_type.clone(),
            },
            OutputDerivation::Literal { output, value } => Self::Literal {
                output: output.clone(),
                value: serde_json::to_value(value)
                    .map_err(|source| ActorError::Codec { source })?,
                secret: value.is_secret(),
            },
            OutputDerivation::ForwardInput { output, input } => Self::ForwardInput {
                output: output.clone(),
                input: input.clone(),
            },
            OutputDerivation::CollectInput { output, input } => Self::CollectInput {
                output: output.clone(),
                input: input.clone(),
            },
        })
    }

    pub fn into_runtime(self) -> OutputDerivation {
        match self {
            Self::KnownType { output, value_type } => {
                OutputDerivation::KnownType { output, value_type }
            }
            Self::Literal {
                output,
                value,
                secret,
            } => {
                let value = ValueRef::from(value);
                OutputDerivation::Literal {
                    output,
                    value: if secret { value.into_secret() } else { value },
                }
            }
            Self::ForwardInput { output, input } => {
                OutputDerivation::ForwardInput { output, input }
            }
            Self::CollectInput { output, input } => {
                OutputDerivation::CollectInput { output, input }
            }
        }
    }
}

/// Serializable wire form of `ContextReference`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedContextReference {
    pub output: String,
    pub label: String,
}

impl From<&ContextReference> for SerializedContextReference {
    fn from(reference: &ContextReference) -> Self {
        Self {
            output: reference.output.clone(),
            label: reference.label.clone(),
        }
    }
}

impl From<SerializedContextReference> for ContextReference {
    fn from(reference: SerializedContextReference) -> Self {
        Self {
            output: reference.output,
            label: reference.label,
        }
    }
}

/// Serializable wire form of `NodeMetadata` (excluding Rust-local `typed_generation`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedNodeMetadata {
    pub ports: SerializedNodePorts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stream_outputs: Vec<PortSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive_outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub input_bindings: BTreeMap<String, InputBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_derivations: Vec<SerializedOutputDerivation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_references: Vec<SerializedContextReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<StdinRequirement>,
}

impl SerializedNodeMetadata {
    pub fn from_runtime(metadata: &NodeMetadata) -> Result<Self, ActorError> {
        let output_derivations = metadata
            .output_derivations
            .iter()
            .map(SerializedOutputDerivation::from_runtime)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            ports: SerializedNodePorts::from(&metadata.ports),
            stream_outputs: metadata.stream_outputs.clone(),
            exclusive_outputs: metadata.exclusive_outputs.clone(),
            input_bindings: metadata.input_bindings.clone(),
            output_derivations,
            context_references: metadata
                .context_references
                .iter()
                .map(SerializedContextReference::from)
                .collect(),
            stdin: metadata.stdin.clone(),
        })
    }

    pub fn into_runtime(self) -> NodeMetadata {
        NodeMetadata {
            ports: self.ports.into(),
            stream_outputs: self.stream_outputs,
            exclusive_outputs: self.exclusive_outputs,
            input_bindings: self.input_bindings,
            output_derivations: self
                .output_derivations
                .into_iter()
                .map(SerializedOutputDerivation::into_runtime)
                .collect(),
            context_references: self
                .context_references
                .into_iter()
                .map(ContextReference::from)
                .collect(),
            stdin: self.stdin,
            // Actor boundaries always serialize through ValueRef maps rather than direct Rust types.
            typed_generation: None,
        }
    }
}

/// Referenced upstream outputs and portals supplied to an Actor invocation.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorContextRefs {
    pub values: WireValues,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skipped: BTreeSet<String>,
}

impl Default for ActorContextRefs {
    fn default() -> Self {
        Self {
            values: WireValues::encode(&BTreeMap::new()),
            skipped: BTreeSet::new(),
        }
    }
}

/// W3C trace context headers propagated across Actor RPC boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorTraceContext {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// Wire form of `NodeResult` preserving secret sensitivity markers.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedNodeResult {
    pub outputs: WireValues,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skipped: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_summary: Option<LoopSummary>,
}

impl SerializedNodeResult {
    pub fn encode(result: &NodeResult) -> Self {
        Self {
            outputs: WireValues::encode(&result.outputs),
            skipped: result.skipped.clone(),
            loop_summary: result.loop_summary.clone(),
        }
    }

    pub fn decode(self) -> Result<NodeResult, ActorError> {
        Ok(NodeResult {
            outputs: self.outputs.decode()?,
            skipped: self.skipped,
            loop_summary: self.loop_summary,
        })
    }
}

/// Wire form of `NodeEvent`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActorEvent {
    Input {
        inputs: WireValues,
        #[serde(default)]
        context_refs: ActorContextRefs,
    },
    Timer {},
    UpstreamClosed {},
}

/// Wire form of `TimerUpdate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActorTimerUpdate {
    Keep {},
    Cancel {},
    Set { secs: u64, nanos: u32 },
}

impl From<crate::TimerUpdate> for ActorTimerUpdate {
    fn from(update: crate::TimerUpdate) -> Self {
        match update {
            crate::TimerUpdate::Keep => Self::Keep {},
            crate::TimerUpdate::Cancel => Self::Cancel {},
            crate::TimerUpdate::Set(duration) => Self::Set {
                secs: duration.as_secs(),
                nanos: duration.subsec_nanos(),
            },
        }
    }
}

impl From<ActorTimerUpdate> for crate::TimerUpdate {
    fn from(update: ActorTimerUpdate) -> Self {
        match update {
            ActorTimerUpdate::Keep {} => Self::Keep,
            ActorTimerUpdate::Cancel {} => Self::Cancel,
            ActorTimerUpdate::Set { secs, nanos } => Self::Set(Duration::new(secs, nanos)),
        }
    }
}

/// Wire form of `BatchInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorBatchInfo {
    pub item_count: usize,
    pub reason: FlushReason,
}

impl From<BatchInfo> for ActorBatchInfo {
    fn from(info: BatchInfo) -> Self {
        Self {
            item_count: info.item_count,
            reason: info.reason,
        }
    }
}

impl From<ActorBatchInfo> for BatchInfo {
    fn from(info: ActorBatchInfo) -> Self {
        Self {
            item_count: info.item_count,
            reason: info.reason,
        }
    }
}

/// Wire form of `EventEmission`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorEventEmission {
    pub result: SerializedNodeResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<ActorBatchInfo>,
}

/// Wire form of `EventEffects` plus refreshed `buffered_items`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorEventEffects {
    #[serde(default)]
    pub emissions: Vec<ActorEventEmission>,
    pub timer: ActorTimerUpdate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffered_items: Option<usize>,
}

/// Error classification preserved across Actor boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorErrorKind {
    BuildFailed,
    BusinessFailed,
    ExecutionFailed,
    InputDecode,
    OutputEncode,
    Cancelled,
    Protocol,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorErrorPayload {
    pub kind: ActorErrorKind,
    pub message: String,
}

#[derive(Debug, Snafu)]
#[snafu(display("{message}"))]
pub struct RemoteBusinessError {
    pub message: String,
}

impl ActorErrorPayload {
    pub fn from_build_error(error: &NodeBuildError) -> Self {
        Self {
            kind: ActorErrorKind::BuildFailed,
            message: error.to_string(),
        }
    }

    pub fn from_execution_error(error: &NodeExecutionError) -> Self {
        let kind = match error {
            NodeExecutionError::BusinessFailed { .. } => ActorErrorKind::BusinessFailed,
            NodeExecutionError::InputDecode { .. } => ActorErrorKind::InputDecode,
            NodeExecutionError::OutputEncode { .. } => ActorErrorKind::OutputEncode,
            _ => ActorErrorKind::ExecutionFailed,
        };
        Self {
            kind,
            message: error.to_string(),
        }
    }

    pub fn into_build_error(self) -> NodeBuildError {
        let error: Box<dyn std::error::Error + Send + Sync> = Box::new(ActorError::Remote {
            kind: self.kind,
            message: self.message,
        });
        error.into()
    }

    pub fn into_execution_error(self) -> NodeExecutionError {
        match self.kind {
            ActorErrorKind::BusinessFailed => {
                crate::NodeBusinessFailedSnafu.into_error(Box::new(RemoteBusinessError {
                    message: self.message,
                })
                    as Box<dyn std::error::Error + Send + Sync>)
            }
            ActorErrorKind::Cancelled => crate::StreamExecutionSnafu {
                message: self.message,
            }
            .build()
            .into(),
            _ => crate::NodeExecutionFailedSnafu {
                message: self.message,
            }
            .build(),
        }
    }
}

/// Envelope for requests sent from a client/compiler to a Node Actor.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorRequest {
    pub request_id: u64,
    pub payload: ActorRequestPayload,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActorRequestPayload {
    Health {},
    Shutdown {},
    Describe {},
    Prepare {
        kind: String,
        config: Value,
        instantiate: bool,
    },
    CloseInstance {
        instance_id: u64,
    },
    Cancel {
        target_request_id: u64,
    },
    EmitAck {
        target_request_id: u64,
        seq: u64,
    },
    InvokeTask {
        instance_id: u64,
        inputs: WireValues,
        #[serde(default)]
        context_refs: ActorContextRefs,
        #[serde(default)]
        trace: ActorTraceContext,
    },
    InvokeTaskStream {
        instance_id: u64,
        inputs: WireValues,
        #[serde(default)]
        context_refs: ActorContextRefs,
        emit_connected: bool,
        #[serde(default)]
        trace: ActorTraceContext,
    },
    OnEvent {
        instance_id: u64,
        event: ActorEvent,
        now_secs: u64,
        now_nanos: u32,
        #[serde(default)]
        trace: ActorTraceContext,
    },
    StartStream {
        instance_id: u64,
        inputs: WireValues,
        #[serde(default)]
        context_refs: ActorContextRefs,
        #[serde(default)]
        trace: ActorTraceContext,
    },
}

/// Envelope for responses and streaming frames sent from a Node Actor to a client.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorResponse {
    pub request_id: u64,
    pub payload: ActorResponsePayload,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActorResponsePayload {
    Ok {},
    DescribeReply {
        runtime_version: String,
        kinds: Vec<KindCapability>,
    },
    PrepareReply {
        metadata: SerializedNodeMetadata,
        executor_kind: ActorExecutorKind,
        supports_success_dependencies: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        buffered_items: Option<usize>,
    },
    TaskResult {
        result: SerializedNodeResult,
    },
    Emit {
        seq: u64,
        result: SerializedNodeResult,
    },
    EventReply {
        effects: ActorEventEffects,
    },
    StreamFinished {},
    Error {
        error: ActorErrorPayload,
    },
}

/// Returns the current runtime package version for Actor compatibility checks.
pub fn runtime_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        ConfigTemplate, EmissionSink, Emitter, EventContext, EventEffects, EventEmission,
        EventNode, ExecutionContext, Inputs, NodeEvent, NodeExecution, NodeFactory, NodeMetadata,
        NodePortContract, NodePorts, NodeRegistration, NodeRegistry, Outputs, PreparedNode,
        StreamCancellation, StreamError, StreamNode, TaskNode, TaskStreamNode, TimerUpdate,
    };
    use serde_json::json;
    use std::{
        os::unix::net::UnixListener,
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    struct EchoTemplateTask {
        template: ConfigTemplate,
    }

    impl NodePortContract for EchoTemplateTask {
        fn ports(&self) -> NodePorts {
            NodePorts {
                inputs: vec![PortSpec::new("text", ValueType::String, true)],
                outputs: vec![PortSpec::new("out", ValueType::String, true)],
            }
        }
    }

    impl TaskNode for EchoTemplateTask {
        fn execute(
            &self,
            inputs: Inputs,
            ctx: &mut ExecutionContext,
        ) -> Result<NodeResult, NodeExecutionError> {
            let prefix = self
                .template
                .resolve(ctx)
                .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;
            let text = inputs.get("text").unwrap();
            if text.as_str() == Some("business_fail") {
                return Err(crate::NodeBusinessFailedSnafu.into_error(
                    Box::new(RemoteBusinessError {
                        message: "expected business failure".into(),
                    }) as Box<dyn std::error::Error + Send + Sync>,
                ));
            }
            if text.as_str() == Some("wait_cancel") {
                while ctx.cancellation().failure().is_none() {
                    thread::sleep(Duration::from_millis(10));
                }
                return Err(ctx.cancellation().failure().unwrap().into());
            }
            let combined = format!(
                "{}:{}",
                prefix.as_str().unwrap_or(""),
                text.as_str().unwrap_or("")
            );
            let value = ValueRef::from(combined).inherit_secrets(&[prefix, text.clone()]);
            Ok(Outputs::from([("out".into(), value)]).into())
        }
    }

    fn echo_task_factory(config: Value) -> Result<PreparedNode, NodeBuildError> {
        let template = ConfigTemplate::parse(config["prefix"].clone())
            .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;
        let metadata = NodeMetadata {
            context_references: template.references("prefix"),
            ..NodeMetadata::default()
        };
        PreparedNode::new(EchoTemplateTask { template }, metadata)
    }

    struct CounterTaskStream;

    impl NodePortContract for CounterTaskStream {
        fn ports(&self) -> NodePorts {
            NodePorts {
                inputs: vec![PortSpec::new("count", ValueType::Int64, true)],
                outputs: vec![PortSpec::new("total", ValueType::Int64, true)],
            }
        }

        fn stream_outputs(&self) -> Vec<PortSpec> {
            vec![PortSpec::new("chunk", ValueType::Int64, true)]
        }
    }

    impl TaskStreamNode for CounterTaskStream {
        fn execute(
            &self,
            inputs: Inputs,
            _context: &mut ExecutionContext,
            emitter: &mut Emitter<'_>,
        ) -> Result<NodeResult, NodeExecutionError> {
            let count = inputs["count"].as_i64().unwrap();
            for i in 0..count {
                if emitter.is_connected() {
                    emitter.send(Outputs::from([("chunk".into(), i.into())]).into())?;
                }
            }
            Ok(Outputs::from([("total".into(), count.into())]).into())
        }
    }

    fn counter_task_stream_factory(_config: Value) -> Result<PreparedNode, NodeBuildError> {
        PreparedNode::task_stream(CounterTaskStream, NodeMetadata::default())
    }

    struct BatchEvent {
        items: Vec<ValueRef>,
    }

    impl NodePortContract for BatchEvent {
        fn ports(&self) -> NodePorts {
            NodePorts {
                inputs: vec![PortSpec::new("item", ValueType::Int64, true)],
                outputs: vec![PortSpec::new(
                    "batch",
                    ValueType::List(Box::new(ValueType::Int64)),
                    true,
                )],
            }
        }
    }

    impl EventNode for BatchEvent {
        fn on_event(
            &mut self,
            event: NodeEvent,
            context: &EventContext<'_>,
        ) -> Result<EventEffects, NodeExecutionError> {
            match event {
                NodeEvent::Input(inputs) => {
                    self.items.push(inputs["item"].clone());
                    if self.items.len() >= 2 {
                        let batch = std::mem::take(&mut self.items);
                        let count = batch.len();
                        Ok(EventEffects {
                            emissions: vec![EventEmission {
                                result: Outputs::from([("batch".into(), ValueRef::array(batch))])
                                    .into(),
                                batch: Some(BatchInfo {
                                    item_count: count,
                                    reason: FlushReason::SizeExceed,
                                }),
                            }],
                            timer: TimerUpdate::Cancel,
                        })
                    } else {
                        Ok(EventEffects {
                            emissions: Vec::new(),
                            timer: TimerUpdate::Set(context.now + Duration::from_millis(250)),
                        })
                    }
                }
                NodeEvent::Timer | NodeEvent::UpstreamClosed => {
                    if self.items.is_empty() {
                        Ok(EventEffects::default())
                    } else {
                        let batch = std::mem::take(&mut self.items);
                        let count = batch.len();
                        Ok(EventEffects {
                            emissions: vec![EventEmission {
                                result: Outputs::from([("batch".into(), ValueRef::array(batch))])
                                    .into(),
                                batch: Some(BatchInfo {
                                    item_count: count,
                                    reason: FlushReason::UpstreamClosed,
                                }),
                            }],
                            timer: TimerUpdate::Cancel,
                        })
                    }
                }
            }
        }

        fn buffered_items(&self) -> Option<usize> {
            Some(self.items.len())
        }
    }

    fn batch_event_factory(_config: Value) -> Result<PreparedNode, NodeBuildError> {
        PreparedNode::event(BatchEvent { items: Vec::new() }, NodeMetadata::default())
    }

    struct RangeStream;

    impl NodePortContract for RangeStream {
        fn ports(&self) -> NodePorts {
            NodePorts {
                inputs: vec![PortSpec::new("n", ValueType::Int64, true)],
                outputs: vec![PortSpec::new("item", ValueType::Int64, true)],
            }
        }
    }

    impl StreamNode for RangeStream {
        fn execute(
            &mut self,
            inputs: Inputs,
            _context: &mut ExecutionContext,
            emitter: &mut Emitter<'_>,
        ) -> Result<(), NodeExecutionError> {
            let n = inputs["n"].as_i64().unwrap();
            for i in 0..n {
                emitter.send(Outputs::from([("item".into(), i.into())]).into())?;
            }
            Ok(())
        }
    }

    fn range_stream_factory(_config: Value) -> Result<PreparedNode, NodeBuildError> {
        PreparedNode::stream(RangeStream, NodeMetadata::default())
    }

    static TEST_REGISTRATIONS: [NodeRegistration; 4] = [
        NodeRegistration {
            kind: "test.actor.echo",
            factory: NodeFactory::Plain(echo_task_factory),
        },
        NodeRegistration {
            kind: "test.actor.task_stream",
            factory: NodeFactory::Plain(counter_task_stream_factory),
        },
        NodeRegistration {
            kind: "test.actor.batch",
            factory: NodeFactory::Plain(batch_event_factory),
        },
        NodeRegistration {
            kind: "test.actor.range",
            factory: NodeFactory::Plain(range_stream_factory),
        },
    ];

    struct VecSink(Arc<Mutex<Vec<NodeResult>>>);

    impl EmissionSink for VecSink {
        fn send(&mut self, result: NodeResult) -> Result<(), StreamError> {
            self.0.lock().unwrap().push(result);
            Ok(())
        }
    }

    #[test]
    fn actor_host_and_client_support_all_four_node_contracts_and_cancellation() {
        let mut host_registry = NodeRegistry::default();
        for reg in &TEST_REGISTRATIONS {
            host_registry.register(reg).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("actor.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let shutdown = StreamCancellation::default();
        let host_shutdown = shutdown.clone();
        let host_thread = thread::spawn(move || {
            host::serve_listener(listener, Arc::new(host_registry), host_shutdown).unwrap();
        });

        let conn = client::ActorConnection::connect(&socket_path).unwrap();
        conn.health().unwrap();
        let (version, kinds) = conn.describe().unwrap();
        assert_eq!(version, runtime_version());
        assert_eq!(kinds.len(), 4);

        let mut client_registry = NodeRegistry::default();
        for cap in &kinds {
            client_registry
                .register_dynamic(Arc::new(client::ActorNodeProvider::new(
                    cap.kind.clone(),
                    conn.clone(),
                    true,
                )))
                .unwrap();
        }

        // 1. TaskNode with ConfigTemplate, secret propagation, BusinessFailed, and Cancellation.
        let echo = client_registry
            .resolve("test.actor.echo")
            .unwrap()
            .instantiate(json!({"prefix": {"$ref": "params.secret_prefix"}}))
            .unwrap();
        assert_eq!(echo.metadata.context_references.len(), 1);
        let task = echo.execution.as_task_node().unwrap();

        let mut ctx = ExecutionContext::default();
        ctx.set_actor_references(
            Outputs::from([(
                "params.secret_prefix".into(),
                ValueRef::from("tok").into_secret(),
            )]),
            BTreeSet::new(),
        );
        let result = task
            .execute(Inputs::from([("text".into(), "hi".into())]), &mut ctx)
            .unwrap();
        assert_eq!(result.outputs["out"].as_str(), Some("tok:hi"));
        assert!(result.outputs["out"].is_secret());

        let err = task
            .execute(
                Inputs::from([("text".into(), "business_fail".into())]),
                &mut ctx,
            )
            .unwrap_err();
        assert!(matches!(err, NodeExecutionError::BusinessFailed { .. }));

        let cancel = StreamCancellation::default();
        let cancel_trigger = cancel.clone();
        ctx.set_cancellation(cancel);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_trigger.cancel(
                crate::StreamExecutionSnafu {
                    message: "cancelled in test".to_owned(),
                }
                .build(),
            );
        });
        let err = task
            .execute(
                Inputs::from([("text".into(), "wait_cancel".into())]),
                &mut ctx,
            )
            .unwrap_err();
        cancel_thread.join().unwrap();
        assert!(err.to_string().contains("cancelled"), "{err}");

        // 2. TaskStreamNode with rendezvous emissions + terminal output.
        let ts = client_registry
            .resolve("test.actor.task_stream")
            .unwrap()
            .instantiate(json!({}))
            .unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut sink = VecSink(Arc::clone(&captured));
        let mut ts_ctx = ExecutionContext::default();
        let ts_result = ts
            .execution
            .as_task_node()
            .unwrap()
            .execute_with_sink(
                Inputs::from([("count".into(), 3i64.into())]),
                &mut ts_ctx,
                &mut sink,
            )
            .unwrap();
        assert_eq!(ts_result.outputs["total"].as_i64(), Some(3));
        let chunks: Vec<i64> = captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.outputs["chunk"].as_i64().unwrap())
            .collect();
        assert_eq!(chunks, vec![0, 1, 2]);

        // 3. EventNode with two isolated instances, timers, buffered_items, and flush.
        let ev1 = client_registry
            .resolve("test.actor.batch")
            .unwrap()
            .instantiate(json!({}))
            .unwrap();
        let ev2 = client_registry
            .resolve("test.actor.batch")
            .unwrap()
            .instantiate(json!({}))
            .unwrap();
        let (NodeExecution::Event(mut ev1), NodeExecution::Event(ev2)) =
            (ev1.execution, ev2.execution)
        else {
            panic!("expected EventNode");
        };
        let ev_ctx = EventContext {
            now: Duration::from_secs(1),
            input: None,
        };
        let e1 = ev1
            .on_event(
                NodeEvent::Input(Inputs::from([("item".into(), 10i64.into())])),
                &ev_ctx,
            )
            .unwrap();
        assert!(e1.emissions.is_empty());
        assert_eq!(e1.timer, TimerUpdate::Set(Duration::from_millis(1250)));
        assert_eq!(ev1.buffered_items(), Some(1));
        assert_eq!(ev2.buffered_items(), Some(0));

        let e2 = ev1
            .on_event(
                NodeEvent::Input(Inputs::from([("item".into(), 20i64.into())])),
                &ev_ctx,
            )
            .unwrap();
        assert_eq!(e2.emissions.len(), 1);
        assert_eq!(e2.emissions[0].batch.unwrap().item_count, 2);
        assert_eq!(e2.timer, TimerUpdate::Cancel);
        assert_eq!(ev1.buffered_items(), Some(0));

        // 4. StreamNode producer with backpressure ACK.
        let st = client_registry
            .resolve("test.actor.range")
            .unwrap()
            .instantiate(json!({}))
            .unwrap();
        let NodeExecution::Stream(mut stream_node) = st.execution else {
            panic!("expected StreamNode");
        };
        let produced = Arc::new(Mutex::new(Vec::new()));
        let mut stream_sink = VecSink(Arc::clone(&produced));
        let mut st_ctx = ExecutionContext::default();
        let mut emitter = Emitter::new(
            "range",
            &st.metadata.ports.outputs,
            StreamCancellation::default(),
            &mut stream_sink,
        );
        stream_node
            .execute(
                Inputs::from([("n".into(), 4i64.into())]),
                &mut st_ctx,
                &mut emitter,
            )
            .unwrap();
        let items: Vec<i64> = produced
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.outputs["item"].as_i64().unwrap())
            .collect();
        assert_eq!(items, vec![0, 1, 2, 3]);

        conn.shutdown().unwrap();
        conn.close_transport();
        host_thread.join().unwrap();
    }
}
