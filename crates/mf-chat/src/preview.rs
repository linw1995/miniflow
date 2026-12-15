use crate::{ChatError, Invocation, SubAgentEventEnvelope, TextDelta, ToolCallDelta, error::*};
use mf_runtime::{NodeEnum, NodeValue, StreamCancellation, StreamDelivery};
use snafu::ensure;
use std::sync::mpsc;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, NodeValue)]
pub struct ToolOutputContext {
    pub model_call_id: String,
    pub tool_call_id: String,
    pub name: String,
}

/// A replaceable display snapshot, not an argument delta or a terminal tool result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, NodeValue)]
pub struct ToolOutputUpdate {
    pub context: ToolOutputContext,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, NodeEnum)]
#[serde(tag = "kind")]
#[value(tag = "kind")]
pub enum PreviewDelta {
    Text { delta: TextDelta },
    ToolCall { delta: ToolCallDelta },
    ToolOutput { delta: ToolOutputUpdate },
    SubAgent { delta: SubAgentEventEnvelope },
}

impl From<TextDelta> for PreviewDelta {
    fn from(delta: TextDelta) -> Self {
        Self::Text { delta }
    }
}

impl From<ToolCallDelta> for PreviewDelta {
    fn from(delta: ToolCallDelta) -> Self {
        Self::ToolCall { delta }
    }
}

impl From<SubAgentEventEnvelope> for PreviewDelta {
    fn from(delta: SubAgentEventEnvelope) -> Self {
        Self::SubAgent { delta }
    }
}

/// A stream within one model call. Argument IDs and names are late wire hints, not keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewPart<S> {
    Text,
    Arguments(u64),
    Output(S),
}

impl<S: AsRef<str>> PreviewPart<S> {
    pub fn as_deref(&self) -> PreviewPart<&str> {
        match self {
            Self::Text => PreviewPart::Text,
            Self::Arguments(index) => PreviewPart::Arguments(*index),
            Self::Output(id) => PreviewPart::Output(id.as_ref()),
        }
    }

    pub fn is_snapshot(&self) -> bool {
        matches!(self, Self::Output(_))
    }
}

impl PreviewPart<&str> {
    pub fn into_owned(self) -> PreviewPart<String> {
        match self {
            Self::Text => PreviewPart::Text,
            Self::Arguments(index) => PreviewPart::Arguments(index),
            Self::Output(id) => PreviewPart::Output(id.to_owned()),
        }
    }
}

/// The common display projection, without copying a potentially large fragment.
pub struct PreviewFragment<'a> {
    pub model_call_id: &'a str,
    pub part: PreviewPart<&'a str>,
    pub tool_id: Option<&'a str>,
    pub name: Option<&'a str>,
    pub body: &'a str,
}

impl PreviewFragment<'_> {
    pub fn matches_stream(&self, model_call_id: &str, part: PreviewPart<&str>) -> bool {
        self.model_call_id == model_call_id && self.part == part
    }
}

pub(crate) const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;

pub(crate) fn validate_text_delta(delta: &TextDelta, field: &'static str) -> Result<(), ChatError> {
    ensure!(
        !delta.text.is_empty() && !delta.model_call_id.trim().is_empty(),
        InvalidSnafu {
            field,
            reason: "requires nonempty text and a model call identity"
        }
    );
    Ok(())
}

pub(crate) fn validate_tool_call_delta(
    delta: &ToolCallDelta,
    field: &'static str,
) -> Result<(), ChatError> {
    ensure!(
        !delta.model_call_id.trim().is_empty()
            && (!delta.arguments.is_empty()
                || [&delta.id, &delta.name]
                    .into_iter()
                    .flatten()
                    .any(|hint| !hint.trim().is_empty())),
        InvalidSnafu {
            field,
            reason: "requires a model call identity and an argument fragment or wire hint"
        }
    );
    Ok(())
}

pub(crate) fn validate_tool_output_update(
    delta: &ToolOutputUpdate,
    field: &'static str,
) -> Result<(), ChatError> {
    ensure!(
        [
            &delta.context.model_call_id,
            &delta.context.tool_call_id,
            &delta.context.name
        ]
        .into_iter()
        .all(|s| !s.trim().is_empty())
            && (1..=MAX_TOOL_OUTPUT_BYTES).contains(&delta.value.len()),
        InvalidSnafu {
            field,
            reason: "requires model and tool identities and a nonempty snapshot up to 16 KiB"
        }
    );
    Ok(())
}

impl PreviewDelta {
    pub fn fragment(&self) -> Option<PreviewFragment<'_>> {
        match self {
            Self::Text { delta } => Some(PreviewFragment {
                model_call_id: &delta.model_call_id,
                part: PreviewPart::Text,
                tool_id: None,
                name: None,
                body: &delta.text,
            }),
            Self::ToolCall { delta } => Some(PreviewFragment {
                model_call_id: &delta.model_call_id,
                part: PreviewPart::Arguments(delta.index),
                tool_id: delta.id.as_deref(),
                name: delta.name.as_deref(),
                body: &delta.arguments,
            }),
            Self::ToolOutput { delta } => Some(PreviewFragment {
                model_call_id: &delta.context.model_call_id,
                part: PreviewPart::Output(&delta.context.tool_call_id),
                tool_id: Some(&delta.context.tool_call_id),
                name: Some(&delta.context.name),
                body: &delta.value,
            }),
            Self::SubAgent { .. } => None,
        }
    }

    pub fn validate(&self) -> Result<(), ChatError> {
        match self {
            Self::ToolOutput { delta } => validate_tool_output_update(delta, "tool_output stream")?,
            Self::Text { delta } => validate_text_delta(delta, "answer stream")?,
            Self::ToolCall { delta } => validate_tool_call_delta(delta, "tool_call_delta stream")?,
            Self::SubAgent { delta } => delta.validate()?,
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, NodeValue)]
pub struct PreviewEvent {
    pub invocation: Invocation,
    pub delta: PreviewDelta,
}

impl PreviewEvent {
    pub fn validate(&self) -> Result<(), ChatError> {
        ensure!(
            !self.invocation.session_id.trim().is_empty()
                && !self.invocation.turn_id.trim().is_empty()
                && !self.invocation.call_id.trim().is_empty(),
            InvalidSnafu {
                field: "conversation preview",
                reason: "requires nonblank invocation identities"
            }
        );
        self.delta.validate()
    }
}

type Consume = dyn Fn(PreviewEvent, &StreamCancellation) -> Result<(), ChatError> + Send + Sync;

pub struct PreviewConsumer {
    consume: Box<Consume>,
    seal_drafts: Option<Box<dyn Fn() + Send + Sync>>,
}

pub struct PreviewReceiver(mpsc::Receiver<PreviewEvent>);

const PREVIEW_QUEUE_CAPACITY: usize = 64;

impl PreviewConsumer {
    /// Runs a callback while draining the Flow, independently of rendering.
    /// Keep it nonblocking; an error from the callback fails native delivery.
    pub fn new(
        consume: impl Fn(PreviewEvent, &StreamCancellation) -> Result<(), ChatError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            consume: Box::new(consume),
            seal_drafts: None,
        }
    }

    /// Pin any display read view immediately before storage retires its drafts. This
    /// callback must not wait for subscription receipts, rendering, or provider I/O.
    pub fn with_draft_seal(mut self, seal: impl Fn() + Send + Sync + 'static) -> Self {
        self.seal_drafts = Some(Box::new(seal));
        self
    }

    pub(crate) fn take_draft_seal(&mut self) -> Option<Box<dyn Fn() + Send + Sync>> {
        self.seal_drafts.take()
    }

    pub fn send(
        &self,
        event: PreviewEvent,
        receipt: StreamDelivery,
        cancellation: &StreamCancellation,
    ) -> Result<(), ChatError> {
        check_cancellation(cancellation)?;
        (self.consume)(event, cancellation)?;
        receipt.acknowledge()?;
        check_cancellation(cancellation)
    }

    /// Delivers an out-of-band preview event (such as an observer-projected sub-agent update)
    /// without a runtime stream delivery receipt.
    pub fn notify(
        &self,
        event: PreviewEvent,
        cancellation: &StreamCancellation,
    ) -> Result<(), ChatError> {
        check_cancellation(cancellation)?;
        (self.consume)(event, cancellation)?;
        check_cancellation(cancellation)
    }

    /// Offers previews to a bounded subscription without waiting for its reader.
    /// New previews are discarded when the queue is full or its receiver is dropped.
    pub fn channel() -> (Self, PreviewReceiver) {
        let (sender, receiver) = mpsc::sync_channel(PREVIEW_QUEUE_CAPACITY);
        let consumer = Self::new(move |event, _| {
            let _ = sender.try_send(event);
            Ok(())
        });
        (consumer, PreviewReceiver(receiver))
    }
}

fn check_cancellation(cancellation: &StreamCancellation) -> Result<(), ChatError> {
    if let Some(error) = cancellation.failure() {
        return Err(error.into());
    }
    Ok(())
}

impl PreviewReceiver {
    pub fn try_recv(&self) -> Result<PreviewEvent, mpsc::TryRecvError> {
        self.0.try_recv()
    }

    pub fn recv(&self) -> Result<PreviewEvent, mpsc::RecvError> {
        self.0.recv()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_native_and_serde_codecs_preserve_text_and_tool_event_kinds() {
        let invocation = Invocation::new("session");
        for delta in [
            TextDelta {
                text: "text".into(),
                model_call_id: "model".into(),
            }
            .into(),
            ToolCallDelta {
                model_call_id: "model".into(),
                index: 0,
                arguments: "{\"query\":".into(),
                id: Some("call".into()),
                name: None,
            }
            .into(),
        ] {
            let event = PreviewEvent {
                invocation: invocation.clone(),
                delta,
            };
            event.validate().unwrap();
            assert_eq!(
                PreviewEvent::from_values(event.clone().into_values().unwrap()).unwrap(),
                event
            );
            assert_eq!(
                serde_json::from_value::<PreviewEvent>(serde_json::to_value(&event).unwrap())
                    .unwrap(),
                event
            );
        }
        let mut event = PreviewEvent {
            invocation,
            delta: TextDelta {
                text: "text".into(),
                model_call_id: "model".into(),
            }
            .into(),
        };
        event.invocation.call_id.clear();
        assert!(event.validate().is_err());
    }
}
