use crate::{
    CALL_TOOL_FINISHED_EVENT, CALL_TOOL_STARTED_EVENT, DeadlineRangeSnafu, EncodePayloadSnafu,
    InvalidInputSnafu, McpExecutionError, PreparedConfig, PublicationSnafu, RequestTimeoutSnafu,
    ServiceCallSnafu,
    client::{McpClient, close_service},
    sanitize_endpoint_for_telemetry, transport,
};
use mf_runtime::{
    ExecutionContext, FutureExecutionError, NodeBuildError, NodeExecutionError, NodeFactory,
    NodeMetadata, NodeRegistration, NodeValue, PreparedNode, TypedEmitter, TypedNodeResult,
    TypedTaskStreamNode, ValueRef,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, NumberOrString, ProgressToken,
    RequestMetaObject, ResourceContents,
};
use serde_json::{Map, Value};
use snafu::{IntoError, OptionExt, ResultExt, ensure};
use std::{
    collections::BTreeSet,
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

pub const CALL_TOOL_KIND: &str = "builtin.mcp.call_tool";

const PROGRESS_CHANNEL_CAPACITY: usize = 32;
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, NodeValue)]
pub struct CallToolInputs {
    pub name: String,
    pub arguments: Option<ValueRef>,
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct CallToolEmission {
    pub progress: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct CallToolOutputs {
    pub status: String,
    pub is_error: bool,
    pub content: String,
    pub blocks: Vec<ValueRef>,
    pub structured_content: Option<ValueRef>,
}

struct CallToolNode {
    config: PreparedConfig,
    client: McpClient,
}

impl CallToolNode {
    fn validate(inputs: &CallToolInputs) -> Result<Option<Map<String, Value>>, McpExecutionError> {
        ensure!(
            !inputs.name.trim().is_empty(),
            InvalidInputSnafu {
                path: "/name",
                requirement: "a nonblank MCP tool name",
            }
        );
        if let Some(timeout_ms) = inputs.timeout_ms {
            ensure!(
                timeout_ms > 0,
                InvalidInputSnafu {
                    path: "/timeout_ms",
                    requirement: "a positive integer",
                }
            );
        }
        match &inputs.arguments {
            None => Ok(None),
            Some(value) => {
                let json = serde_json::to_value(value).context(EncodePayloadSnafu {
                    operation: "call_tool",
                })?;
                match json {
                    Value::Object(map) => Ok(Some(map)),
                    _ => InvalidInputSnafu {
                        path: "/arguments",
                        requirement: "a JSON object",
                    }
                    .fail(),
                }
            }
        }
    }

    fn execute_call(
        &self,
        inputs: CallToolInputs,
        context: &ExecutionContext,
        emitter: &mut TypedEmitter<'_, '_, CallToolEmission>,
    ) -> Result<CallToolOutputs, NodeExecutionError> {
        let arguments = Self::validate(&inputs)?;
        let origin = Instant::now();
        let resolved = self
            .config
            .resolve(context)
            .map_err(McpExecutionError::from)?;
        let timeout_ms = inputs.timeout_ms.map_or(resolved.timeout_ms, |input_ms| {
            input_ms.min(resolved.timeout_ms)
        });
        let deadline = origin
            .checked_add(Duration::from_millis(timeout_ms))
            .context(DeadlineRangeSnafu)?;

        let capture_errors = resolved.capture_errors;
        let call_id = uuid::Uuid::new_v4().to_string();
        let endpoint_label = sanitize_endpoint_for_telemetry(&resolved.endpoint);
        let tool_name = inputs.name.clone();

        context.check_future_limits(Some(deadline))?;

        mf_telemetry::events::record(
            CALL_TOOL_STARTED_EVENT,
            serde_json::json!({
                "call_id": call_id,
                "endpoint": endpoint_label,
                "tool_name": tool_name,
            }),
        );

        let streaming = emitter.is_connected();
        let (progress_tx, mut progress_rx) = if streaming {
            let (tx, rx) = mpsc::channel(PROGRESS_CHANNEL_CAPACITY);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let mut params = CallToolRequestParams::new(inputs.name);
        if let Some(arguments) = arguments {
            params = params.with_arguments(arguments);
        }
        if streaming {
            let token = ProgressToken(NumberOrString::String(
                uuid::Uuid::new_v4().to_string().into(),
            ));
            params.meta = Some(RequestMetaObject::with_progress_token(token));
        }

        let call_future = transport::bind(async {
            let service = self
                .client
                .connect(&resolved, "call_tool", progress_tx)
                .await?;
            let result = service
                .peer()
                .call_tool(params)
                .await
                .context(ServiceCallSnafu {
                    operation: "call_tool",
                });
            close_service(service).await;
            result
        })?;

        let result = drive_call_with_progress(
            Box::pin(call_future),
            &mut progress_rx,
            context,
            emitter,
            deadline,
            timeout_ms,
        );

        match result {
            Ok(call_result) => {
                let outputs = convert_call_tool_result(call_result)?;
                mf_telemetry::events::record(
                    CALL_TOOL_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "tool_name": tool_name,
                        "is_error": outputs.is_error,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                    }),
                );
                Ok(outputs)
            }
            Err(CallOutcomeError::CapturedEligible(error)) if capture_errors => {
                // Never swallow cancellation even when capture_errors is enabled.
                context.check_future_limits(None)?;
                let message = error.to_string();
                mf_telemetry::events::record(
                    CALL_TOOL_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "tool_name": tool_name,
                        "is_error": true,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "error": message,
                    }),
                );
                Ok(CallToolOutputs {
                    status: "tool_error".into(),
                    is_error: true,
                    content: message,
                    blocks: Vec::new(),
                    structured_content: None,
                })
            }
            Err(CallOutcomeError::CapturedEligible(error)) => {
                mf_telemetry::events::record(
                    CALL_TOOL_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "tool_name": tool_name,
                        "is_error": true,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "error": error.to_string(),
                    }),
                );
                Err(error.into())
            }
            Err(CallOutcomeError::Fatal(error)) => {
                mf_telemetry::events::record(
                    CALL_TOOL_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "tool_name": tool_name,
                        "is_error": true,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "error": error.to_string(),
                    }),
                );
                Err(error)
            }
        }
    }
}

enum CallOutcomeError {
    CapturedEligible(McpExecutionError),
    Fatal(NodeExecutionError),
}

fn map_call_limit_error(source: FutureExecutionError, timeout_ms: u64) -> CallOutcomeError {
    match source {
        FutureExecutionError::DeadlineExceeded => CallOutcomeError::CapturedEligible(
            RequestTimeoutSnafu {
                operation: "call_tool",
                timeout_ms,
            }
            .into_error(source),
        ),
        other => CallOutcomeError::Fatal(other.into()),
    }
}

enum PollStep {
    Progress(String),
    Done(Result<CallToolResult, McpExecutionError>),
}

fn drive_call_with_progress<'a, F>(
    mut call_future: Pin<Box<F>>,
    progress_rx: &mut Option<mpsc::Receiver<String>>,
    context: &ExecutionContext,
    emitter: &mut TypedEmitter<'_, '_, CallToolEmission>,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<CallToolResult, CallOutcomeError>
where
    F: Future<Output = Result<CallToolResult, McpExecutionError>> + 'a,
{
    let mut last_emitted_at: Option<Instant> = None;
    let mut pending_progress: Option<String> = None;

    loop {
        let step = context
            .execute_future(
                poll_fn(|cx| {
                    if let Some(rx) = progress_rx.as_mut() {
                        match rx.poll_recv(cx) {
                            Poll::Ready(Some(message)) => {
                                return Poll::Ready(PollStep::Progress(message));
                            }
                            Poll::Ready(None) => {
                                *progress_rx = None;
                            }
                            Poll::Pending => {}
                        }
                    }
                    match call_future.as_mut().poll(cx) {
                        Poll::Ready(result) => Poll::Ready(PollStep::Done(result)),
                        Poll::Pending => Poll::Pending,
                    }
                }),
                Some(deadline),
            )
            .map_err(|source| map_call_limit_error(source, timeout_ms))?;

        match step {
            PollStep::Progress(message) => {
                context
                    .check_future_limits(Some(deadline))
                    .map_err(|source| map_call_limit_error(source, timeout_ms))?;
                let now = Instant::now();
                let should_emit = last_emitted_at
                    .is_none_or(|prev| now.duration_since(prev) >= PROGRESS_MIN_INTERVAL);
                if should_emit {
                    publish_progress(emitter, message)
                        .map_err(|err| CallOutcomeError::Fatal(err.into()))?;
                    last_emitted_at = Some(now);
                    pending_progress = None;
                } else {
                    pending_progress = Some(message);
                }
            }
            PollStep::Done(result) => {
                // Drain any final queued progress before completing.
                if let Some(rx) = progress_rx.as_mut() {
                    while let Ok(message) = rx.try_recv() {
                        pending_progress = Some(message);
                    }
                }
                if let Some(message) = pending_progress.take() {
                    publish_progress(emitter, message)
                        .map_err(|err| CallOutcomeError::Fatal(err.into()))?;
                }
                context
                    .check_future_limits(Some(deadline))
                    .map_err(|source| map_call_limit_error(source, timeout_ms))?;
                return result.map_err(CallOutcomeError::CapturedEligible);
            }
        }
    }
}

fn publish_progress(
    emitter: &mut TypedEmitter<'_, '_, CallToolEmission>,
    message: String,
) -> Result<(), McpExecutionError> {
    emitter
        .send(TypedNodeResult {
            outputs: CallToolEmission {
                progress: Some(message),
            },
            skipped: BTreeSet::new(),
            loop_summary: None,
        })
        .context(PublicationSnafu)
}

pub fn convert_call_tool_result(
    result: CallToolResult,
) -> Result<CallToolOutputs, McpExecutionError> {
    let is_error = result.is_error.unwrap_or(false);
    let mut blocks = Vec::with_capacity(result.content.len());
    let mut text_parts = Vec::new();
    for block in &result.content {
        let serialized = serde_json::to_value(block).context(EncodePayloadSnafu {
            operation: "call_tool",
        })?;
        blocks.push(ValueRef::from(serialized));
        text_parts.push(render_content_block(block));
    }

    let structured_content = result.structured_content.map(ValueRef::from);
    let content = if !text_parts.is_empty() {
        text_parts.join("\n")
    } else if let Some(structured) = &structured_content {
        serde_json::to_string(structured).context(EncodePayloadSnafu {
            operation: "call_tool",
        })?
    } else {
        String::new()
    };

    Ok(CallToolOutputs {
        status: if is_error {
            "tool_error".into()
        } else {
            "succeeded".into()
        },
        is_error,
        content,
        blocks,
        structured_content,
    })
}

fn render_content_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) => {
            format!(
                "[image: {} ({} base64 bytes)]",
                image.mime_type,
                image.data.len()
            )
        }
        ContentBlock::Audio(audio) => {
            format!(
                "[audio: {} ({} base64 bytes)]",
                audio.mime_type,
                audio.data.len()
            )
        }
        ContentBlock::Resource(embedded) => match &embedded.resource {
            ResourceContents::TextResourceContents { uri, text, .. } => {
                format!("[resource: {uri}]\n{text}")
            }
            ResourceContents::BlobResourceContents {
                uri,
                mime_type,
                blob,
                ..
            } => {
                let mime = mime_type.as_deref().unwrap_or("application/octet-stream");
                format!("[resource: {uri} ({mime}, {} base64 bytes)]", blob.len())
            }
            _ => serde_json::to_string(&embedded.resource).unwrap_or_default(),
        },
        ContentBlock::ResourceLink(resource) => match resource.description.as_deref() {
            Some(desc) if !desc.trim().is_empty() => {
                format!(
                    "[resource_link: {} ({}) - {desc}]",
                    resource.name, resource.uri
                )
            }
            _ => format!("[resource_link: {} ({})]", resource.name, resource.uri),
        },
        _ => serde_json::to_string(block).unwrap_or_default(),
    }
}

impl TypedTaskStreamNode for CallToolNode {
    type Input = CallToolInputs;
    type Output = CallToolOutputs;
    type Emission = CallToolEmission;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
        emitter: &mut TypedEmitter<'_, '_, Self::Emission>,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        let outputs = self.execute_call(inputs, context, emitter)?;
        let mut skipped = BTreeSet::new();
        if outputs.structured_content.is_none() {
            skipped.insert("structured_content".into());
        }
        Ok(TypedNodeResult {
            outputs,
            skipped,
            loop_summary: None,
        })
    }
}

pub fn prepare_call_tool(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task_stream(
        CallToolNode {
            config,
            client: McpClient::default(),
        },
        metadata,
    )
}

inventory::submit! {
    NodeRegistration {
        kind: CALL_TOOL_KIND,
        factory: NodeFactory::Plain(prepare_call_tool),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_text_multiblock_and_structured_results() {
        let link_with_desc: rmcp::model::Resource = serde_json::from_value(json!({
            "uri": "file:///a.txt",
            "name": "a.txt",
            "description": "Report"
        }))
        .unwrap();
        let link_no_desc: rmcp::model::Resource = serde_json::from_value(json!({
            "uri": "file:///b.txt",
            "name": "b.txt"
        }))
        .unwrap();
        let mut result = CallToolResult::success(vec![
            ContentBlock::text("first line"),
            ContentBlock::image("AAAA", "image/png"),
            ContentBlock::audio("BBBB", "audio/wav"),
            ContentBlock::resource(ResourceContents::text("hello", "file:///note.txt")),
            ContentBlock::resource(ResourceContents::BlobResourceContents {
                uri: "file:///bin.dat".into(),
                mime_type: None,
                blob: "CCCC".into(),
                meta: None,
            }),
            ContentBlock::resource_link(link_with_desc),
            ContentBlock::resource_link(link_no_desc),
        ]);
        result.structured_content = Some(json!({"count": 2}));
        let outputs = convert_call_tool_result(result).unwrap();
        assert_eq!(outputs.status, "succeeded");
        assert!(!outputs.is_error);
        assert!(outputs.content.contains("first line"));
        assert!(
            outputs
                .content
                .contains("[image: image/png (4 base64 bytes)]")
        );
        assert!(
            outputs
                .content
                .contains("[audio: audio/wav (4 base64 bytes)]")
        );
        assert!(
            outputs
                .content
                .contains("[resource: file:///note.txt]\nhello")
        );
        assert!(
            outputs
                .content
                .contains("[resource: file:///bin.dat (application/octet-stream, 4 base64 bytes)]")
        );
        assert!(
            outputs
                .content
                .contains("[resource_link: a.txt (file:///a.txt) - Report]")
        );
        assert!(
            outputs
                .content
                .contains("[resource_link: b.txt (file:///b.txt)]")
        );
        assert_eq!(outputs.blocks.len(), 7);
        assert_eq!(outputs.structured_content, Some(json!({"count": 2}).into()));
        let cloned = outputs.clone();
        assert_eq!(cloned, outputs);
        assert!(!format!("{cloned:?}").is_empty());

        let structured_only = CallToolResult::structured(json!({"ok": true}));
        let structured_outputs = convert_call_tool_result(structured_only).unwrap();
        assert_eq!(structured_outputs.content, "{\"ok\":true}");

        let empty = CallToolResult::success(Vec::new());
        let empty_outputs = convert_call_tool_result(empty).unwrap();
        assert!(empty_outputs.content.is_empty());

        let err = CallToolResult::error(vec![ContentBlock::text("not found")]);
        let err_outputs = convert_call_tool_result(err).unwrap();
        assert_eq!(err_outputs.status, "tool_error");
        assert!(err_outputs.is_error);
        assert_eq!(err_outputs.content, "not found");
        assert!(err_outputs.structured_content.is_none());

        let emission = CallToolEmission {
            progress: Some("step".into()),
        };
        assert!(!format!("{:?}", emission.clone()).is_empty());
    }

    #[test]
    fn rejects_blank_name_non_object_arguments_and_zero_timeout() {
        let blank = CallToolInputs {
            name: " ".into(),
            arguments: None,
            timeout_ms: None,
        };
        assert!(!format!("{:?}", blank.clone()).is_empty());
        assert!(CallToolNode::validate(&blank).is_err());
        assert!(
            CallToolNode::validate(&CallToolInputs {
                name: "echo".into(),
                arguments: Some(json!("not-object").into()),
                timeout_ms: None,
            })
            .is_err()
        );
        assert!(
            CallToolNode::validate(&CallToolInputs {
                name: "echo".into(),
                arguments: Some(json!({}).into()),
                timeout_ms: Some(0),
            })
            .is_err()
        );
    }
}
