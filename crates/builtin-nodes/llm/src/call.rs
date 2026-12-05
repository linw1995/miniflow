//! Shared transcript validation and OpenAI-compatible function tool conversion.

use crate::{
    ChatMessage, InvalidInputSnafu, LlmExecutionError, LlmInputs, UnsupportedOutputSnafu,
    finish_reason, reported_usage,
};
use mf_runtime::{NodeEnum, NodeValue, ValueRef};
use rig_core::{completion::CompletionRequest, message as rig};
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: ValueRef,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: ValueRef,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub content: String,
}

impl From<ToolResult> for ChatMessage {
    fn from(result: ToolResult) -> Self {
        Self::ToolResult {
            tool_call_id: result.tool_call_id,
            content: result.content,
            metadata: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct ToolCallEvent {
    pub model_call_id: String,
    pub call: ToolCall,
}

/// A raw argument fragment or an identity hint from the primary Chat Completions choice.
/// Hint-only records have an empty argument string and do not change accumulated arguments.
/// Neither kind of preview is a tool call ready for dispatch.
#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct ToolCallDelta {
    pub model_call_id: String,
    pub index: u64,
    pub arguments: String,
    pub id: Option<String>,
    pub name: Option<String>,
}

impl ToolCall {
    pub fn from_provider(call: rig::ToolCall) -> Result<Self, LlmExecutionError> {
        let id = call.id.wire().into_owned();
        ensure!(
            !id.trim().is_empty() && valid_name(call.function.name.as_str()),
            crate::InvalidResponseSnafu {
                requirement: "nonblank tool call IDs and valid tool names"
            }
        );
        let arguments = match call.function.invalid_arguments {
            None => serde_json::Value::Object(call.function.arguments),
            Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(value) => value,
                Err(_) => {
                    return crate::InvalidResponseSnafu {
                        requirement: "valid JSON tool call arguments",
                    }
                    .fail();
                }
            },
        };
        Ok(Self {
            id,
            name: call.function.name.into(),
            arguments: arguments.into(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, NodeEnum)]
pub enum CallOutcome {
    #[value(rename = "completed")]
    Completed,
    #[value(rename = "tool_calls")]
    ToolCalls,
    #[value(rename = "truncated")]
    Truncated,
    #[value(rename = "refused")]
    Refused,
    #[value(rename = "incomplete")]
    Incomplete,
    #[value(rename = "context_overflow")]
    ContextOverflow,
    #[value(rename = "failed")]
    Failed,
}

#[derive(Clone, Debug, NodeValue)]
pub struct CallResult {
    pub outcome: CallOutcome,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptMode {
    /// Every tool call has a matching result; an empty context snapshot is valid.
    Complete,
    /// Only the final tool-call batch may have results still outstanding.
    Partial,
}

#[derive(Clone, Debug, PartialEq, Eq, Snafu)]
#[snafu(display("message transcript `{path}` requires {requirement}"))]
pub struct TranscriptError {
    pub path: String,
    pub requirement: &'static str,
}

/// Validates message structure without provider configuration or request construction.
///
/// Empty transcripts are valid. Callers enforce request- or turn-specific requirements,
/// such as a nonempty request or a final assistant answer, separately.
pub fn validate_transcript(
    messages: &[ChatMessage],
    mode: TranscriptMode,
) -> Result<(), TranscriptError> {
    let mut validator = TranscriptValidator::default();
    for (index, message) in messages.iter().enumerate() {
        validator.message(message, &format!("/messages/{index}"))?;
    }
    validator.finish(mode, "/messages")
}

#[derive(Default)]
struct TranscriptValidator<'a> {
    pending: BTreeMap<&'a str, &'a str>,
    seen: BTreeSet<&'a str>,
}

impl<'a> TranscriptValidator<'a> {
    fn message(
        &mut self,
        message: &'a ChatMessage,
        path: &str,
    ) -> Result<Option<&'a str>, TranscriptError> {
        if !matches!(message, ChatMessage::ToolResult { .. }) {
            require_transcript(
                self.pending.is_empty(),
                path,
                "all pending tool results before another system, user or assistant message",
            )?;
        }
        match message {
            ChatMessage::System { content, .. } | ChatMessage::User { content, .. } => {
                require_transcript(
                    !content.is_empty(),
                    &format!("{path}/content"),
                    "nonempty text",
                )?;
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            } => {
                let calls = tool_calls.as_deref().unwrap_or_default();
                require_transcript(
                    !content.is_empty() || !calls.is_empty(),
                    &format!("{path}/content"),
                    "nonempty text or tool calls",
                )?;
                for (index, call) in calls.iter().enumerate() {
                    let path = format!("{path}/tool_calls/{index}");
                    require_transcript(
                        !call.id.trim().is_empty(),
                        &format!("{path}/id"),
                        "a nonblank tool call ID",
                    )?;
                    require_transcript(
                        self.seen.insert(call.id.as_str()),
                        &format!("{path}/id"),
                        "unique tool call IDs",
                    )?;
                    require_transcript(
                        valid_name(&call.name),
                        &format!("{path}/name"),
                        "a tool name of 1-64 ASCII letters, digits, underscores or hyphens",
                    )?;
                    self.pending.insert(call.id.as_str(), call.name.as_str());
                }
            }
            ChatMessage::ToolResult { tool_call_id, .. } => {
                return self.tool_result(tool_call_id, path).map(Some);
            }
        }
        Ok(None)
    }

    fn tool_result(&mut self, id: &str, path: &str) -> Result<&'a str, TranscriptError> {
        self.pending.remove(id).context(TranscriptSnafu {
            path: format!("{path}/tool_call_id"),
            requirement: "a tool_call_id matching one pending assistant call",
        })
    }

    fn finish(self, mode: TranscriptMode, path: &str) -> Result<(), TranscriptError> {
        require_transcript(
            mode == TranscriptMode::Partial || self.pending.is_empty(),
            path,
            "a result for every pending tool call",
        )
    }
}

fn require_transcript(
    condition: bool,
    path: &str,
    requirement: &'static str,
) -> Result<(), TranscriptError> {
    ensure!(condition, TranscriptSnafu { path, requirement });
    Ok(())
}

pub fn prepare_request(inputs: &LlmInputs) -> Result<CompletionRequest, LlmExecutionError> {
    let mut names = BTreeSet::new();
    let mut tools = Vec::new();
    for (index, tool) in inputs.tools.iter().enumerate() {
        let path = format!("/tools/{index}");
        require(
            valid_name(&tool.name),
            &path,
            "a tool name of 1-64 ASCII letters, digits, underscores or hyphens",
        )?;
        require(names.insert(&tool.name), &path, "unique tool names")?;
        require(
            tool.input_schema.as_object().is_some()
                && tool.input_schema["type"].as_str() == Some("object"),
            &path,
            "an object JSON Schema with type `object`",
        )?;
        tools.push(rig_core::completion::ToolDefinition::new(
            rig::ToolName::new(tool.name.clone()).expect("validated tool name"),
            tool.description.clone(),
            serde_json::to_value(&tool.input_schema).context(crate::EncodeRequestSnafu)?,
        ));
    }

    let mut validator = TranscriptValidator::default();
    let mut messages = Vec::new();
    for (index, message) in inputs.messages.iter().enumerate() {
        let tool_name = validator
            .message(message, &format!("/messages/{index}"))
            .context(crate::TranscriptSnafu)?;
        let converted = match message {
            ChatMessage::System { content, .. } => rig::Message::System {
                content: content.clone(),
            },
            ChatMessage::User { content, .. } => rig::Message::user(content),
            ChatMessage::Assistant {
                content: text,
                tool_calls,
                ..
            } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(rig::AssistantContent::Text(text.clone().into()));
                }
                for call in tool_calls.as_deref().unwrap_or_default() {
                    content.push(rig::AssistantContent::ToolCall(rig::ToolCall::from_wire(
                        call.id.clone(),
                        rig::ToolFunction::new(
                            rig::ToolName::new(call.name.clone()).expect("validated tool name"),
                            serde_json::to_value(&call.arguments)
                                .context(crate::EncodeRequestSnafu)?,
                        ),
                    )));
                }
                rig::Message::Assistant(rig::AssistantMessage::new(content))
            }
            ChatMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } => rig::Message::tool_results(vec![encode_tool_result(
                tool_call_id,
                content,
                tool_name.expect("validated tool result matched an assistant call"),
            )]),
        };
        messages.push(converted);
    }
    if !inputs.tool_results.is_empty() {
        let results = inputs
            .tool_results
            .iter()
            .enumerate()
            .map(|(index, result)| {
                validator
                    .tool_result(&result.tool_call_id, &format!("/tool_results/{index}"))
                    .map(|name| encode_tool_result(&result.tool_call_id, &result.content, name))
            })
            .collect::<Result<Vec<_>, _>>()
            .context(crate::TranscriptSnafu)?;
        messages.push(rig::Message::tool_results(results));
    }
    validator
        .finish(
            TranscriptMode::Complete,
            if inputs.tool_results.is_empty() {
                "/messages"
            } else {
                "/tool_results"
            },
        )
        .context(crate::TranscriptSnafu)?;
    require(!messages.is_empty(), "/messages", "a nonempty message list")?;
    Ok(CompletionRequest::from(messages).tools(tools))
}

fn encode_tool_result(id: &str, content: &str, name: &str) -> rig::ToolResult {
    rig::ToolResult {
        call: rig::CallId::from_wire(id),
        name: rig::ToolName::new(name).expect("validated pending tool name"),
        content: vec![rig::ToolResultContent::Text(content.into())],
        is_error: false,
    }
}

pub fn assistant_message(result: &CallResult) -> ChatMessage {
    ChatMessage::Assistant {
        content: result.text.clone(),
        metadata: None,
        tool_calls: (!result.tool_calls.is_empty()).then(|| result.tool_calls.clone()),
    }
}

fn require(
    condition: bool,
    path: &str,
    requirement: &'static str,
) -> Result<(), LlmExecutionError> {
    ensure!(condition, InvalidInputSnafu { path, requirement });
    Ok(())
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub fn terminal_result(
    response: rig_core::completion::CompletionResponse,
) -> Result<CallResult, LlmExecutionError> {
    // Validate counters even when callers only consume the structured response.
    reported_usage(&response.usage)?;
    let finish_reason = finish_reason(&response);
    let truncated = finish_reason.as_deref() == Some("length");
    let unfinished: BTreeSet<String> = response
        .unfinished_calls()
        .map(|call| call.id.wire().into_owned())
        .collect();
    if !truncated {
        ensure!(
            unfinished.is_empty(),
            crate::InvalidResponseSnafu {
                requirement: "complete tool calls with valid JSON object arguments"
            }
        );
    }
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut seen = BTreeSet::new();
    for block in response.choice {
        match block {
            rig::AssistantContent::Text(part) => {
                text.push_str(&part.text);
            }
            rig::AssistantContent::ToolCall(call) => {
                if truncated
                    && (call.function.invalid_arguments.is_some()
                        || unfinished.contains(call.id.wire().as_ref()))
                {
                    continue;
                }
                let call = ToolCall::from_provider(call)?;
                ensure!(
                    seen.insert(call.id.clone()),
                    crate::InvalidResponseSnafu {
                        requirement: "unique tool call IDs"
                    }
                );
                tool_calls.push(call);
            }
            rig::AssistantContent::Reasoning(_) => {}
            _ => return UnsupportedOutputSnafu.fail(),
        }
    }
    let outcome = match finish_reason.as_deref() {
        Some("length") => CallOutcome::Truncated,
        Some("content_filter") => CallOutcome::Refused,
        _ if !tool_calls.is_empty() => CallOutcome::ToolCalls,
        Some("stop") | None if !text.is_empty() => CallOutcome::Completed,
        _ => CallOutcome::Incomplete,
    };
    Ok(CallResult {
        outcome,
        text,
        tool_calls,
        finish_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{InputValue, OutputValue};
    use rig_core::completion::{CompletionResponse, FinishReason, Usage};
    use serde_json::{Value, json};

    #[test]
    fn assistant_messages_round_trip_with_tool_results() {
        let call = rig::ToolCall::from_wire(
            "one",
            rig::ToolFunction::new(rig::ToolName::new("lookup").unwrap(), json!({"id":42})),
        );
        let choice = vec![
            rig::AssistantContent::Text("Checking".into()),
            rig::AssistantContent::ToolCall(call),
        ];
        let mut response_content = vec![rig::AssistantContent::reasoning("hidden")];
        response_content.extend(choice.clone());
        let response = CompletionResponse::new(
            response_content,
            Usage::default(),
            rig::Origin::new("openai.chat", "openai", "example"),
            Value::Null,
        )
        .with_finish_reason(FinishReason::ToolCalls);
        let result = terminal_result(response).unwrap();
        assert_eq!(result.outcome, CallOutcome::ToolCalls);
        assert_eq!(result.text, "Checking");
        let encoded_message = assistant_message(&result).encode().unwrap();
        assert!(
            !encoded_message
                .as_object()
                .unwrap()
                .contains_key("reasoning")
        );
        assert_eq!(
            encoded_message["tool_calls"][0],
            json!({"id":"one", "name":"lookup", "arguments":{"id":42}})
        );
        let request = prepare_request(&LlmInputs {
            messages: vec![
                ChatMessage::User {
                    content: "Hello".into(),
                    metadata: None,
                },
                ChatMessage::decode(encoded_message).unwrap(),
                ToolResult {
                    content: "42".into(),
                    tool_call_id: "one".into(),
                }
                .into(),
            ],
            tools: Vec::new(),
            tool_results: Vec::new(),
        })
        .unwrap();
        assert_eq!(
            *request.chat_history[1],
            rig::Message::Assistant(rig::AssistantMessage::new(choice))
        );
        assert!(request.tool_choice.is_none());
    }

    #[test]
    fn duplicate_calls_fail_and_length_limited_calls_are_never_actionable() {
        let call = rig::AssistantContent::ToolCall(rig::ToolCall::from_wire(
            "one",
            rig::ToolFunction::new(rig::ToolName::new("lookup").unwrap(), json!({})),
        ));
        let duplicate = CompletionResponse::new(
            vec![call.clone(), call.clone()],
            Usage::default(),
            rig::Origin::new("openai.chat", "openai", "example"),
            Value::Null,
        );
        assert!(matches!(
            terminal_result(duplicate),
            Err(LlmExecutionError::InvalidResponse { .. })
        ));
        let unfinished = CompletionResponse::new(
            vec![call.clone()],
            Usage::default(),
            rig::Origin::new("openai.chat", "openai", "example"),
            Value::Null,
        )
        .with_unfinished_calls([rig::CallId::from_wire("one")]);
        assert!(matches!(
            terminal_result(unfinished),
            Err(LlmExecutionError::InvalidResponse { .. })
        ));
        let truncated = CompletionResponse::new(
            vec![call],
            Usage::default(),
            rig::Origin::new("openai.chat", "openai", "example"),
            Value::Null,
        )
        .with_finish_reason(FinishReason::Length);
        assert_eq!(
            terminal_result(truncated).unwrap().outcome,
            CallOutcome::Truncated
        );
    }

    #[test]
    fn explicit_results_match_call_ids_in_one_rig_batch() {
        let input = LlmInputs::from_values(
            [
                (
                    "messages".into(),
                    json!([{"role":"assistant","content":"","tool_calls":[
                        {"id":"first","name":"lookup","arguments":{"key":"a"}},
                        {"id":"second","name":"lookup","arguments":{"key":"b"}},
                        {"id":"third","name":"store","arguments":{"key":"c"}}
                    ]}])
                    .into(),
                ),
                (
                    "tool_results".into(),
                    json!([
                        {"tool_call_id":"second","content":"B"},
                        {"tool_call_id":"third","content":"C"},
                        {"tool_call_id":"first","content":"A"}
                    ])
                    .into(),
                ),
            ]
            .into(),
        )
        .unwrap();
        let request = prepare_request(&input).unwrap();
        assert_eq!(request.chat_history.len(), 2);
        let rig::Message::Assistant(assistant) = &*request.chat_history[0] else {
            panic!("expected one assistant call batch");
        };
        assert_eq!(assistant.content.len(), 3);
        let rig::Message::User { content } = &*request.chat_history[1] else {
            panic!("expected one tool result batch");
        };
        assert_eq!(content.len(), 3);
        for (item, (id, name, text)) in content.iter().zip([
            ("second", "lookup", "B"),
            ("third", "store", "C"),
            ("first", "lookup", "A"),
        ]) {
            let rig::UserContent::ToolResult(result) = item else {
                panic!("expected a tool result without synthetic user text");
            };
            assert_eq!(result.call.wire(), id);
            assert_eq!(result.name.as_str(), name);
            assert_eq!(
                result.content,
                vec![rig::ToolResultContent::Text(text.into())]
            );
        }
    }
}
