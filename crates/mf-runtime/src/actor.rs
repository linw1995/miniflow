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
            if count < 0 {
                return crate::NodeExecutionFailedSnafu {
                    message: "negative count".to_owned(),
                }
                .fail();
            }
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
                    if inputs["item"].as_i64() == Some(-1) {
                        return crate::NodeExecutionFailedSnafu {
                            message: "bad event item".to_owned(),
                        }
                        .fail();
                    }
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
            if n < 0 {
                return crate::NodeExecutionFailedSnafu {
                    message: "negative stream length".to_owned(),
                }
                .fail();
            }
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

    struct DisconnectedSink;

    impl EmissionSink for DisconnectedSink {
        fn is_connected(&self) -> bool {
            false
        }
        fn send(&mut self, _result: NodeResult) -> Result<(), StreamError> {
            Ok(())
        }
    }

    struct FailingSink;

    impl EmissionSink for FailingSink {
        fn send(&mut self, _result: NodeResult) -> Result<(), StreamError> {
            Err(crate::StreamExecutionSnafu {
                message: "sink failed".to_owned(),
            }
            .build())
        }
    }

    #[test]
    fn actor_wire_types_error_payloads_and_transport_edges() {
        // ExecutorKind round-trip.
        for kind in [
            ExecutorKind::Task,
            ExecutorKind::TaskStream,
            ExecutorKind::Event,
            ExecutorKind::Stream,
        ] {
            let wire = ActorExecutorKind::from(kind);
            assert_eq!(ExecutorKind::from(wire), kind);
        }

        // OutputDerivation round-trip across all 4 variants including secret literals.
        let derivations = vec![
            OutputDerivation::KnownType {
                output: "a".into(),
                value_type: ValueType::String,
            },
            OutputDerivation::Literal {
                output: "b".into(),
                value: ValueRef::from("plain"),
            },
            OutputDerivation::Literal {
                output: "c".into(),
                value: ValueRef::from("secret-tok").into_secret(),
            },
            OutputDerivation::ForwardInput {
                output: "d".into(),
                input: "in_d".into(),
            },
            OutputDerivation::CollectInput {
                output: "e".into(),
                input: "in_e".into(),
            },
        ];
        for derivation in derivations {
            let wire = SerializedOutputDerivation::from_runtime(&derivation).unwrap();
            let round = wire.into_runtime();
            assert_eq!(round, derivation);
            if let (
                OutputDerivation::Literal { value: orig, .. },
                OutputDerivation::Literal { value: back, .. },
            ) = (&derivation, &round)
            {
                assert_eq!(orig.is_secret(), back.is_secret());
            }
        }

        // Error payload classification & reconstruction.
        let build_err: NodeBuildError = (Box::new(std::io::Error::other("bad config"))
            as Box<dyn std::error::Error + Send + Sync>)
            .into();
        let build_payload = ActorErrorPayload::from_build_error(&build_err);
        assert_eq!(build_payload.kind, ActorErrorKind::BuildFailed);
        assert!(
            build_payload
                .into_build_error()
                .to_string()
                .contains("bad config")
        );

        let exec_cases = [
            (
                crate::NodeBusinessFailedSnafu.into_error(Box::new(std::io::Error::other("biz"))
                    as Box<dyn std::error::Error + Send + Sync>),
                ActorErrorKind::BusinessFailed,
            ),
            (
                NodeExecutionError::InputDecode {
                    source: Box::new(crate::InputDecodeError::MissingField { port: "x".into() }),
                },
                ActorErrorKind::InputDecode,
            ),
            (
                NodeExecutionError::OutputEncode {
                    source: Box::new(crate::OutputEncodeError::InvalidValue {
                        port: "y".into(),
                        source: ValueType::String.validate_value(&json!(1)).unwrap_err(),
                    }),
                },
                ActorErrorKind::OutputEncode,
            ),
            (
                crate::NodeExecutionFailedSnafu {
                    message: "boom".to_owned(),
                }
                .build(),
                ActorErrorKind::ExecutionFailed,
            ),
        ];
        for (err, expected_kind) in exec_cases {
            let payload = ActorErrorPayload::from_execution_error(&err);
            assert_eq!(payload.kind, expected_kind);
            let reconstructed = payload.into_execution_error();
            if expected_kind == ActorErrorKind::BusinessFailed {
                assert!(matches!(
                    reconstructed,
                    NodeExecutionError::BusinessFailed { .. }
                ));
            } else {
                assert!(matches!(
                    reconstructed,
                    NodeExecutionError::ExecutionFailed { .. }
                ));
            }
        }
        let cancelled = ActorErrorPayload {
            kind: ActorErrorKind::Cancelled,
            message: "stopped".into(),
        }
        .into_execution_error();
        assert!(matches!(cancelled, NodeExecutionError::PluginFailed { .. }));

        // Transport edge cases: oversize encode, cancelled write/read, EOF, incomplete, oversize read.
        let big = json!({"payload": "x".repeat(256)});
        assert!(transport::encode_frame(&big, 32).is_err());

        let (mut tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        transport::configure_socket(&tx).unwrap();
        transport::configure_socket(&rx).unwrap();
        transport::verify_peer_uid(&rx).unwrap();
        let cancel = StreamCancellation::default();
        cancel.cancel(
            crate::StreamExecutionSnafu {
                message: "pre-cancelled".to_owned(),
            }
            .build(),
        );
        assert!(transport::write_frame(&mut tx, &json!({"ok": 1}), 1024, Some(&cancel)).is_err());
        let mut reader = std::io::BufReader::new(rx);
        assert!(transport::read_frame::<Value>(&mut reader, 1024, Some(&cancel)).is_err());

        // Oversize read frame.
        {
            use std::io::Write;
            let (mut w, r) = std::os::unix::net::UnixStream::pair().unwrap();
            transport::configure_socket(&r).unwrap();
            w.write_all(b"{\"a\":\"0123456789abcdef\"}\n").unwrap();
            let mut r = std::io::BufReader::new(r);
            assert!(transport::read_frame::<Value>(&mut r, 8, None).is_err());
        }
        // Incomplete frame before EOF.
        {
            use std::io::Write;
            let (mut w, r) = std::os::unix::net::UnixStream::pair().unwrap();
            transport::configure_socket(&r).unwrap();
            w.write_all(b"{\"partial\":1").unwrap();
            drop(w);
            let mut r = std::io::BufReader::new(r);
            assert!(transport::read_frame::<Value>(&mut r, 1024, None).is_err());
        }
        // Clean EOF returns Ok(None).
        {
            let (w, r) = std::os::unix::net::UnixStream::pair().unwrap();
            transport::configure_socket(&r).unwrap();
            drop(w);
            let mut r = std::io::BufReader::new(r);
            assert!(
                transport::read_frame::<Value>(&mut r, 1024, None)
                    .unwrap()
                    .is_none()
            );
        }

        // ExecutionContext::set_actor_references with portal and skipped entries.
        let mut ctx = ExecutionContext::default();
        ctx.set_actor_references(
            Outputs::from([("%portal.theme".into(), "dark".into())]),
            BTreeSet::from(["upstream.skipped".into()]),
        );
        assert_eq!(
            ctx.portals().get("theme").and_then(ValueRef::as_str),
            Some("dark")
        );
    }

    #[test]
    fn actor_host_and_client_handle_protocol_errors_reflection_and_sink_failures() {
        use crate::registry::DynamicNodeProvider;
        let mut host_registry = NodeRegistry::default();
        for reg in &TEST_REGISTRATIONS {
            host_registry.register(reg).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("actor-errors.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let shutdown = StreamCancellation::default();
        let host_shutdown = shutdown.clone();
        let host_thread = thread::spawn(move || {
            host::serve_listener(listener, Arc::new(host_registry), host_shutdown).unwrap();
        });

        let conn = client::ActorConnection::connect(&socket_path).unwrap();

        // Reflection-only provider (instantiate = false) exercises non-instantiating prepare + proxy rejection.
        let reflect_provider =
            client::ActorNodeProvider::new("test.actor.echo", conn.clone(), false);
        let reflected = reflect_provider
            .instantiate(json!({"prefix": "p"}))
            .unwrap();
        assert!(
            reflected
                .execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut ExecutionContext::default())
                .is_err()
        );

        // Unknown kind prepare fails with BuildFailed.
        let unknown_provider =
            client::ActorNodeProvider::new("test.actor.missing", conn.clone(), true);
        assert!(unknown_provider.instantiate(json!({})).is_err());

        // TaskStream executed without sink, with disconnected sink (DiscardSink), with failing sink, and with execution error.
        let ts_provider =
            client::ActorNodeProvider::new("test.actor.task_stream", conn.clone(), true);
        let ts = ts_provider.instantiate(json!({})).unwrap();
        let ts_node = ts.execution.as_task_node().unwrap();
        let mut ctx = ExecutionContext::default();
        let plain = ts_node
            .execute(Inputs::from([("count".into(), 2i64.into())]), &mut ctx)
            .unwrap();
        assert_eq!(plain.outputs["total"].as_i64(), Some(2));
        let discarded = ts_node
            .execute_with_sink(
                Inputs::from([("count".into(), 2i64.into())]),
                &mut ctx,
                &mut DisconnectedSink,
            )
            .unwrap();
        assert_eq!(discarded.outputs["total"].as_i64(), Some(2));
        assert!(
            ts_node
                .execute_with_sink(
                    Inputs::from([("count".into(), 2i64.into())]),
                    &mut ctx,
                    &mut FailingSink,
                )
                .is_err()
        );
        assert!(
            ts_node
                .execute_with_sink(
                    Inputs::from([("count".into(), (-1i64).into())]),
                    &mut ctx,
                    &mut DisconnectedSink,
                )
                .is_err()
        );

        // EventNode Timer, UpstreamClosed, and error propagation.
        let ev_provider = client::ActorNodeProvider::new("test.actor.batch", conn.clone(), true);
        let NodeExecution::Event(mut ev) = ev_provider.instantiate(json!({})).unwrap().execution
        else {
            panic!("expected event node");
        };
        let ev_ctx = EventContext {
            now: Duration::from_secs(2),
            input: None,
        };
        let _ = ev
            .on_event(
                NodeEvent::Input(Inputs::from([("item".into(), 7i64.into())])),
                &ev_ctx,
            )
            .unwrap();
        let timer_effects = ev.on_event(NodeEvent::Timer, &ev_ctx).unwrap();
        assert_eq!(timer_effects.emissions.len(), 1);
        let closed_effects = ev.on_event(NodeEvent::UpstreamClosed, &ev_ctx).unwrap();
        assert!(closed_effects.emissions.is_empty());
        assert!(
            ev.on_event(
                NodeEvent::Input(Inputs::from([("item".into(), (-1i64).into())])),
                &ev_ctx,
            )
            .is_err()
        );

        // StreamNode error propagation and sink failure.
        let st_provider = client::ActorNodeProvider::new("test.actor.range", conn.clone(), true);
        let st = st_provider.instantiate(json!({})).unwrap();
        let NodeExecution::Stream(mut st_node) = st.execution else {
            panic!("expected stream node");
        };
        let mut st_ctx = ExecutionContext::default();
        let mut ok_sink = DisconnectedSink;
        let mut emitter = Emitter::new(
            "range",
            &st.metadata.ports.outputs,
            StreamCancellation::default(),
            &mut ok_sink,
        );
        assert!(
            st_node
                .execute(
                    Inputs::from([("n".into(), (-1i64).into())]),
                    &mut st_ctx,
                    &mut emitter,
                )
                .is_err()
        );
        let mut bad_sink = FailingSink;
        let mut bad_emitter = Emitter::new(
            "range",
            &st.metadata.ports.outputs,
            StreamCancellation::default(),
            &mut bad_sink,
        );
        assert!(
            st_node
                .execute(
                    Inputs::from([("n".into(), 2i64.into())]),
                    &mut st_ctx,
                    &mut bad_emitter,
                )
                .is_err()
        );

        // Raw protocol error checks: unknown instance IDs & wrong executor kinds on host.
        {
            let mut raw = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
            transport::configure_socket(&raw).unwrap();
            let mut raw_reader = std::io::BufReader::new(raw.try_clone().unwrap());
            let mut send_recv = |request_id: u64,
                                 payload: ActorRequestPayload|
             -> ActorResponsePayload {
                transport::write_frame(
                    &mut raw,
                    &ActorRequest {
                        request_id,
                        payload,
                    },
                    MAX_ACTOR_DATA_FRAME,
                    None,
                )
                .unwrap();
                transport::read_frame::<ActorResponse>(&mut raw_reader, MAX_ACTOR_DATA_FRAME, None)
                    .unwrap()
                    .unwrap()
                    .payload
            };
            // Prepare one Task instance and one Event instance on this connection.
            let ActorResponsePayload::PrepareReply {
                instance_id: Some(task_id),
                ..
            } = send_recv(
                1,
                ActorRequestPayload::Prepare {
                    kind: "test.actor.echo".into(),
                    config: json!({"prefix": "p"}),
                    instantiate: true,
                },
            )
            else {
                panic!("expected task PrepareReply");
            };
            let ActorResponsePayload::PrepareReply {
                instance_id: Some(event_id),
                ..
            } = send_recv(
                2,
                ActorRequestPayload::Prepare {
                    kind: "test.actor.batch".into(),
                    config: json!({}),
                    instantiate: true,
                },
            )
            else {
                panic!("expected event PrepareReply");
            };

            // Unknown instance IDs across all 4 execution ops.
            let mk_inputs = || crate::callback::WireValues::encode(&Inputs::new());
            for (req_id, payload) in [
                (
                    10,
                    ActorRequestPayload::InvokeTask {
                        instance_id: 9999,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    11,
                    ActorRequestPayload::InvokeTaskStream {
                        instance_id: 9999,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        emit_connected: false,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    12,
                    ActorRequestPayload::OnEvent {
                        instance_id: 9999,
                        event: ActorEvent::Timer {},
                        now_secs: 0,
                        now_nanos: 0,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    13,
                    ActorRequestPayload::StartStream {
                        instance_id: 9999,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
                // Wrong executor kind mismatches.
                (
                    14,
                    ActorRequestPayload::InvokeTask {
                        instance_id: event_id,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    15,
                    ActorRequestPayload::InvokeTaskStream {
                        instance_id: task_id,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        emit_connected: false,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    16,
                    ActorRequestPayload::OnEvent {
                        instance_id: task_id,
                        event: ActorEvent::Timer {},
                        now_secs: 0,
                        now_nanos: 0,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    17,
                    ActorRequestPayload::StartStream {
                        instance_id: task_id,
                        inputs: mk_inputs(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
            ] {
                assert!(
                    matches!(
                        send_recv(req_id, payload),
                        ActorResponsePayload::Error { .. }
                    ),
                    "expected protocol error for request {req_id}"
                );
            }
            assert!(matches!(
                send_recv(
                    18,
                    ActorRequestPayload::CloseInstance {
                        instance_id: task_id
                    }
                ),
                ActorResponsePayload::Ok {}
            ));
        }

        // Drop proxies before shutting down connection so CloseInstance is also exercised via Drop.
        drop(ts);
        drop(ev);
        drop(st_node);
        conn.shutdown().unwrap();
        conn.close_transport();
        host_thread.join().unwrap();
    }

    #[test]
    fn actor_client_handles_unexpected_replies_disconnects_sessions_and_cli_args() {
        use crate::registry::DynamicNodeProvider;
        use std::{ffi::OsString, path::Path};

        // Host CLI socket argument parsing across all forms.
        assert_eq!(
            host::parse_socket_arg_from(
                [OsString::from("--socket"), OsString::from("/tmp/a.sock")],
                None
            )
            .unwrap(),
            PathBuf::from("/tmp/a.sock")
        );
        assert_eq!(
            host::parse_socket_arg_from([OsString::from("--socket=/tmp/b.sock")], None).unwrap(),
            PathBuf::from("/tmp/b.sock")
        );
        assert_eq!(
            host::parse_socket_arg_from(
                Vec::<OsString>::new(),
                Some(OsString::from("/tmp/c.sock"))
            )
            .unwrap(),
            PathBuf::from("/tmp/c.sock")
        );
        assert!(host::parse_socket_arg_from([OsString::from("--socket")], None).is_err());
        assert!(host::parse_socket_arg_from(Vec::<OsString>::new(), None).is_err());

        // parse_hub_grant_bytes ignores grants belonging to a different parent PID.
        let grant_json = serde_json::to_vec(&ActorHubGrant {
            parent: 42,
            sockets: BTreeMap::new(),
        })
        .unwrap();
        assert!(
            client::parse_hub_grant_bytes(&grant_json, 99)
                .unwrap()
                .is_none()
        );
        assert!(
            client::parse_hub_grant_bytes(&grant_json, 42)
                .unwrap()
                .is_some()
        );

        // SpawnedActor failure paths: non-existent binary & early exit.
        assert!(
            client::SpawnedActor::spawn("missing", Path::new("/nonexistent/mf-actor")).is_err()
        );
        let false_bin = if Path::new("/usr/bin/false").is_file() {
            Path::new("/usr/bin/false")
        } else {
            Path::new("/bin/false")
        };
        assert!(client::SpawnedActor::spawn("early-exit", false_bin).is_err());

        // Mock peer returning remote errors, unexpected replies, and disconnecting abruptly.
        let (client_sock, mut server_sock) = std::os::unix::net::UnixStream::pair().unwrap();
        transport::configure_socket(&server_sock).unwrap();
        let conn = client::ActorConnection::from_stream(client_sock).unwrap();
        assert_eq!(format!("{conn:?}"), "ActorConnection");

        let server_thread = thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server_sock.try_clone().unwrap());
            let mut send = |request_id: u64, payload: ActorResponsePayload| {
                transport::write_frame(
                    &mut server_sock,
                    &ActorResponse {
                        request_id,
                        payload,
                    },
                    MAX_ACTOR_DATA_FRAME,
                    None,
                )
                .unwrap();
            };
            let remote_err = |msg: &str| ActorResponsePayload::Error {
                error: ActorErrorPayload {
                    kind: ActorErrorKind::ExecutionFailed,
                    message: msg.to_owned(),
                },
            };
            // 1-3: Error replies to Health, Shutdown, Describe.
            for expected_msg in ["h", "s", "d"] {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                send(req.request_id, remote_err(expected_msg));
            }
            // 4-7: Unexpected replies to Health, Shutdown, Describe, Prepare.
            for _ in 0..4 {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                send(req.request_id, ActorResponsePayload::StreamFinished {});
            }
            // 8-11: Prepare valid proxies for Task, TaskStream, Event, Stream, then reply with unexpected frames.
            for (kind, id) in [
                (ActorExecutorKind::Task, 101),
                (ActorExecutorKind::TaskStream, 102),
                (ActorExecutorKind::Event, 103),
                (ActorExecutorKind::Stream, 104),
            ] {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                let metadata = SerializedNodeMetadata {
                    context_references: vec![
                        SerializedContextReference {
                            output: "dup.ref".into(),
                            label: "dup".into(),
                        },
                        SerializedContextReference {
                            output: "dup.ref".into(),
                            label: "dup2".into(),
                        },
                        SerializedContextReference {
                            output: "skipped.ref".into(),
                            label: "skip".into(),
                        },
                        SerializedContextReference {
                            output: "missing.ref".into(),
                            label: "miss".into(),
                        },
                    ],
                    ..Default::default()
                };
                send(
                    req.request_id,
                    ActorResponsePayload::PrepareReply {
                        metadata,
                        executor_kind: kind,
                        supports_success_dependencies: true,
                        instance_id: Some(id),
                        buffered_items: Some(0),
                    },
                );
            }
            // Unexpected reply to InvokeTask, InvokeTaskStream, OnEvent, StartStream.
            for _ in 0..4 {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                let unexpected = match req.payload {
                    ActorRequestPayload::StartStream { .. } => ActorResponsePayload::Ok {},
                    _ => ActorResponsePayload::StreamFinished {},
                };
                send(req.request_id, unexpected);
            }
            // Read one final request and close without replying so client observes Disconnected.
            let _ = transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None);
        });

        assert!(conn.health().is_err());
        assert!(conn.shutdown().is_err());
        assert!(conn.describe().is_err());
        assert!(conn.health().is_err());
        assert!(conn.shutdown().is_err());
        assert!(conn.describe().is_err());
        assert!(conn.prepare("x", json!({}), true).is_err());

        let task_node = client::ActorNodeProvider::new("m.task", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();
        let ts_node = client::ActorNodeProvider::new("m.ts", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();
        let ev_node = client::ActorNodeProvider::new("m.ev", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();
        let st_node = client::ActorNodeProvider::new("m.st", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();

        assert!(
            ts_node
                .execution
                .as_task_node()
                .unwrap()
                .supports_success_dependencies()
        );

        let mut ctx = ExecutionContext::default();
        ctx.set_actor_references(
            Outputs::from([("dup.ref".into(), "val".into())]),
            BTreeSet::from(["skipped.ref".into()]),
        );
        assert!(
            task_node
                .execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut ctx)
                .is_err()
        );
        assert!(
            ts_node
                .execution
                .as_task_node()
                .unwrap()
                .execute_with_sink(Inputs::new(), &mut ctx, &mut DisconnectedSink)
                .is_err()
        );
        let NodeExecution::Event(mut ev) = ev_node.execution else {
            panic!("expected event");
        };
        assert!(
            ev.on_event(
                NodeEvent::Input(Inputs::new()),
                &EventContext {
                    now: Duration::ZERO,
                    input: Some(&ctx),
                },
            )
            .is_err()
        );
        let NodeExecution::Stream(mut st) = st_node.execution else {
            panic!("expected stream");
        };
        let mut sink = DisconnectedSink;
        let mut emitter = Emitter::new("st", &[], StreamCancellation::default(), &mut sink);
        assert!(st.execute(Inputs::new(), &mut ctx, &mut emitter).is_err());

        // Triggers abrupt disconnect on mock peer.
        assert!(matches!(conn.health(), Err(ActorError::Disconnected)));
        // Sending after closed triggers closed-connection error in start_request.
        assert!(conn.health().is_err());
        conn.close_transport();
        server_thread.join().unwrap();

        // ActorSession::connect_for_runner with empty bindings & connect_with_grant error paths.
        let mut reg = NodeRegistry::default();
        let empty_session = client::ActorSession::connect_for_runner(&[], &mut reg).unwrap();
        drop(empty_session);

        // serve_socket_path with pre-existing stale socket file + ActorSession grant validation.
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("stale.sock");
        std::fs::write(&socket_path, b"stale").unwrap();
        let mut host_reg = NodeRegistry::default();
        host_reg.register(&TEST_REGISTRATIONS[0]).unwrap();
        let shutdown = StreamCancellation::default();
        let serve_sock = socket_path.clone();
        let serve_shutdown = shutdown.clone();
        let host_thread = thread::spawn(move || {
            host::serve_socket_path(&serve_sock, Arc::new(host_reg), serve_shutdown).unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !socket_path.exists()
            || std::os::unix::net::UnixStream::connect(&socket_path).is_err()
        {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }

        let binding = ActorBinding {
            package: "test-pkg".into(),
            fingerprint: "fp1".into(),
            kinds: vec!["test.actor.echo".into()],
            default_binary: "/nonexistent".into(),
            contract_hash: "h".into(),
        };
        // Missing fingerprint in grant.
        let empty_grant = ActorHubGrant {
            parent: 1,
            sockets: BTreeMap::new(),
        };
        assert!(
            client::ActorSession::connect_with_grant(
                std::slice::from_ref(&binding),
                Some(&empty_grant),
                None,
                &mut NodeRegistry::default(),
            )
            .is_err()
        );
        // Relative socket path in grant.
        let rel_grant = ActorHubGrant {
            parent: 1,
            sockets: BTreeMap::from([("fp1".into(), PathBuf::from("relative.sock"))]),
        };
        assert!(
            client::ActorSession::connect_with_grant(
                std::slice::from_ref(&binding),
                Some(&rel_grant),
                None,
                &mut NodeRegistry::default(),
            )
            .is_err()
        );
        // Missing expected kind from actor.
        let ok_grant = ActorHubGrant {
            parent: 1,
            sockets: BTreeMap::from([("fp1".into(), socket_path.clone())]),
        };
        let mut missing_kind_binding = binding.clone();
        missing_kind_binding.kinds = vec!["test.actor.nonexistent".into()];
        assert!(
            client::ActorSession::connect_with_grant(
                &[missing_kind_binding],
                Some(&ok_grant),
                None,
                &mut NodeRegistry::default(),
            )
            .is_err()
        );
        // Duplicate kind registration fails cleanly.
        let mut dup_reg = NodeRegistry::default();
        dup_reg.register(&TEST_REGISTRATIONS[0]).unwrap();
        assert!(
            client::ActorSession::connect_with_grant(
                std::slice::from_ref(&binding),
                Some(&ok_grant),
                None,
                &mut dup_reg,
            )
            .is_err()
        );
        // Valid grant connects and registers dynamic provider.
        let mut live_reg = NodeRegistry::default();
        let session = client::ActorSession::connect_with_grant(
            &[binding],
            Some(&ok_grant),
            None,
            &mut live_reg,
        )
        .unwrap();
        assert!(live_reg.resolve("test.actor.echo").is_some());
        drop(session);

        // Wrong runtime version reported by a mock UnixListener socket.
        let bad_ver_sock = dir.path().join("bad-ver.sock");
        let bad_listener = UnixListener::bind(&bad_ver_sock).unwrap();
        let bad_thread = thread::spawn(move || {
            let (mut s, _) = bad_listener.accept().unwrap();
            transport::configure_socket(&s).unwrap();
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let req = transport::read_frame::<ActorRequest>(&mut r, MAX_ACTOR_CONTROL_FRAME, None)
                .unwrap()
                .unwrap();
            transport::write_frame(
                &mut s,
                &ActorResponse {
                    request_id: req.request_id,
                    payload: ActorResponsePayload::DescribeReply {
                        runtime_version: "0.0.0-mismatch".into(),
                        kinds: vec![],
                    },
                },
                MAX_ACTOR_CONTROL_FRAME,
                None,
            )
            .unwrap();
        });
        let bad_grant = ActorHubGrant {
            parent: 1,
            sockets: BTreeMap::from([("fp1".into(), bad_ver_sock)]),
        };
        assert!(
            client::ActorSession::connect_with_grant(
                &[ActorBinding {
                    package: "bad".into(),
                    fingerprint: "fp1".into(),
                    kinds: vec![],
                    default_binary: "/nonexistent".into(),
                    contract_hash: "h".into(),
                }],
                Some(&bad_grant),
                None,
                &mut NodeRegistry::default(),
            )
            .is_err()
        );
        bad_thread.join().unwrap();

        shutdown.cancel(
            crate::StreamExecutionSnafu {
                message: "done".to_owned(),
            }
            .build(),
        );
        host_thread.join().unwrap();
    }

    #[test]
    fn actor_handles_malformed_wire_values_bad_emit_acks_and_binary_resolution_fallbacks() {
        use crate::registry::DynamicNodeProvider;
        use std::path::Path;

        let bad_wire = || -> crate::callback::WireValues {
            serde_json::from_value(json!({"values": {}, "private": [["ghost"]]})).unwrap()
        };
        let bad_refs = || ActorContextRefs {
            values: bad_wire(),
            skipped: BTreeSet::new(),
        };

        // 1. Host rejects malformed WireValues inputs & context_refs across all 4 execution ops,
        //    plus wrong EmitAck sequence number in ActorEmissionSink.
        let mut host_reg = NodeRegistry::default();
        for reg in &TEST_REGISTRATIONS {
            host_reg.register(reg).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("wire-err.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let shutdown = StreamCancellation::default();
        let host_shutdown = shutdown.clone();
        let host_thread = thread::spawn(move || {
            host::serve_listener(listener, Arc::new(host_reg), host_shutdown).unwrap();
        });

        {
            let mut raw = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
            transport::configure_socket(&raw).unwrap();
            let mut raw_reader = std::io::BufReader::new(raw.try_clone().unwrap());
            let mut send_recv = |request_id: u64, payload: ActorRequestPayload| {
                transport::write_frame(
                    &mut raw,
                    &ActorRequest {
                        request_id,
                        payload,
                    },
                    MAX_ACTOR_DATA_FRAME,
                    None,
                )
                .unwrap();
                transport::read_frame::<ActorResponse>(&mut raw_reader, MAX_ACTOR_DATA_FRAME, None)
                    .unwrap()
                    .unwrap()
                    .payload
            };
            let mut prepare_id = |req_id: u64, kind: &str, cfg: Value| -> u64 {
                let ActorResponsePayload::PrepareReply {
                    instance_id: Some(id),
                    ..
                } = send_recv(
                    req_id,
                    ActorRequestPayload::Prepare {
                        kind: kind.into(),
                        config: cfg,
                        instantiate: true,
                    },
                )
                else {
                    panic!("expected PrepareReply for {kind}");
                };
                id
            };
            let task_id = prepare_id(1, "test.actor.echo", json!({"prefix": "p"}));
            let ts_id = prepare_id(2, "test.actor.task_stream", json!({}));
            let ev_id = prepare_id(3, "test.actor.batch", json!({}));
            let st_id = prepare_id(4, "test.actor.range", json!({}));

            // Invalid inputs + invalid context_refs across all 4 ops.
            for (req_id, payload) in [
                (
                    10,
                    ActorRequestPayload::InvokeTask {
                        instance_id: task_id,
                        inputs: bad_wire(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    11,
                    ActorRequestPayload::InvokeTask {
                        instance_id: task_id,
                        inputs: crate::callback::WireValues::encode(&Inputs::new()),
                        context_refs: bad_refs(),
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    12,
                    ActorRequestPayload::InvokeTaskStream {
                        instance_id: ts_id,
                        inputs: bad_wire(),
                        context_refs: ActorContextRefs::default(),
                        emit_connected: false,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    13,
                    ActorRequestPayload::OnEvent {
                        instance_id: ev_id,
                        event: ActorEvent::Input {
                            inputs: bad_wire(),
                            context_refs: ActorContextRefs::default(),
                        },
                        now_secs: 0,
                        now_nanos: 0,
                        trace: ActorTraceContext::default(),
                    },
                ),
                (
                    14,
                    ActorRequestPayload::StartStream {
                        instance_id: st_id,
                        inputs: bad_wire(),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                ),
            ] {
                assert!(matches!(
                    send_recv(req_id, payload),
                    ActorResponsePayload::Error { .. }
                ));
            }

            // Trigger wrong EmitAck sequence on StartStream so ActorEmissionSink rejects ack 99 != 0.
            transport::write_frame(
                &mut raw,
                &ActorRequest {
                    request_id: 20,
                    payload: ActorRequestPayload::StartStream {
                        instance_id: st_id,
                        inputs: crate::callback::WireValues::encode(&Inputs::from([(
                            "n".into(),
                            1i64.into(),
                        )])),
                        context_refs: ActorContextRefs::default(),
                        trace: ActorTraceContext::default(),
                    },
                },
                MAX_ACTOR_DATA_FRAME,
                None,
            )
            .unwrap();
            let first =
                transport::read_frame::<ActorResponse>(&mut raw_reader, MAX_ACTOR_DATA_FRAME, None)
                    .unwrap()
                    .unwrap();
            assert!(matches!(
                first.payload,
                ActorResponsePayload::Emit { seq: 0, .. }
            ));
            transport::write_frame(
                &mut raw,
                &ActorRequest {
                    request_id: 21,
                    payload: ActorRequestPayload::EmitAck {
                        target_request_id: 20,
                        seq: 99,
                    },
                },
                MAX_ACTOR_CONTROL_FRAME,
                None,
            )
            .unwrap();
            let second =
                transport::read_frame::<ActorResponse>(&mut raw_reader, MAX_ACTOR_DATA_FRAME, None)
                    .unwrap()
                    .unwrap();
            assert!(matches!(second.payload, ActorResponsePayload::Error { .. }));
        }

        shutdown.cancel(
            crate::StreamExecutionSnafu {
                message: "done".to_owned(),
            }
            .build(),
        );
        host_thread.join().unwrap();

        // 2. Client TaskStream & Stream proxies handle malformed Emit decode and abrupt disconnect.
        let (client_sock, mut server_sock) = std::os::unix::net::UnixStream::pair().unwrap();
        transport::configure_socket(&server_sock).unwrap();
        let conn = client::ActorConnection::from_stream(client_sock).unwrap();
        let mock_thread = thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server_sock.try_clone().unwrap());
            let mut send = |request_id: u64, payload: ActorResponsePayload| {
                transport::write_frame(
                    &mut server_sock,
                    &ActorResponse {
                        request_id,
                        payload,
                    },
                    MAX_ACTOR_DATA_FRAME,
                    None,
                )
                .unwrap();
            };
            for (kind, id) in [
                (ActorExecutorKind::TaskStream, 1),
                (ActorExecutorKind::Stream, 2),
            ] {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                send(
                    req.request_id,
                    ActorResponsePayload::PrepareReply {
                        metadata: SerializedNodeMetadata::default(),
                        executor_kind: kind,
                        supports_success_dependencies: false,
                        instance_id: Some(id),
                        buffered_items: None,
                    },
                );
            }
            // Reply to InvokeTaskStream and StartStream with malformed Emit WireValues.
            for _ in 0..2 {
                let req =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None)
                        .unwrap()
                        .unwrap();
                send(
                    req.request_id,
                    ActorResponsePayload::Emit {
                        seq: 0,
                        result: SerializedNodeResult {
                            outputs: bad_wire(),
                            skipped: BTreeSet::new(),
                            loop_summary: None,
                        },
                    },
                );
                // Consume the Cancel sent by the proxy.
                let _ =
                    transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None);
            }
            // Read one more InvokeTaskStream and close socket abruptly to exercise recv_response Disconnected.
            let _ = transport::read_frame::<ActorRequest>(&mut reader, MAX_ACTOR_DATA_FRAME, None);
        });

        let ts = client::ActorNodeProvider::new("m.ts", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();
        let st = client::ActorNodeProvider::new("m.st", conn.clone(), true)
            .instantiate(json!({}))
            .unwrap();
        let mut ctx = ExecutionContext::default();
        let mut sink = DisconnectedSink;
        assert!(
            ts.execution
                .as_task_node()
                .unwrap()
                .execute_with_sink(Inputs::new(), &mut ctx, &mut sink)
                .is_err()
        );
        let NodeExecution::Stream(mut st_node) = st.execution else {
            panic!("expected stream");
        };
        let mut emitter = Emitter::new("st", &[], StreamCancellation::default(), &mut sink);
        assert!(
            st_node
                .execute(Inputs::new(), &mut ctx, &mut emitter)
                .is_err()
        );
        // Abrupt disconnect mid-InvokeTaskStream exercises Disconnected -> map_actor_error(other).
        assert!(
            ts.execution
                .as_task_node()
                .unwrap()
                .execute_with_sink(Inputs::new(), &mut ctx, &mut sink)
                .is_err()
        );
        conn.close_transport();
        mock_thread.join().unwrap();

        // 3. resolve_actor_binary fallback search across adjacent & default_binary + missing error.
        let fake_runner = dir.path().join("my-runner");
        let default_bin = dir.path().join("mf-actor-fallback");
        std::fs::write(&default_bin, b"bin").unwrap();
        let binding = ActorBinding {
            package: "fallback".into(),
            fingerprint: "fp-fall".into(),
            kinds: vec!["fallback.op".into()],
            default_binary: default_bin.to_string_lossy().into_owned(),
            contract_hash: "h".into(),
        };
        assert_eq!(
            client::resolve_actor_binary(&binding, Some(&fake_runner)).unwrap(),
            default_bin
        );
        let missing_binding = ActorBinding {
            default_binary: dir.path().join("nope").to_string_lossy().into_owned(),
            ..binding
        };
        assert!(client::resolve_actor_binary(&missing_binding, Some(Path::new("/tmp/r"))).is_err());
    }
}
