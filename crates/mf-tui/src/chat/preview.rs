use mf_chat::{
    AgentCallFrame, ChatDatabase, ChatMessage, Invocation, PreviewDelta, SubAgentEvent,
    SubAgentEventEnvelope,
    display::{DraftWriter, PreviewSegment},
    subagent::call_path_key,
};
use snafu::Snafu;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

#[derive(Debug, Snafu)]
pub enum PreviewError {
    #[snafu(transparent)]
    Storage { source: mf_chat::ChatError },
    #[snafu(display("application preview does not match the staged draft"))]
    ReceiptMismatch,
}

#[derive(Clone, Debug)]
pub struct LiveSubAgentRun {
    pub call_path: Vec<AgentCallFrame>,
    pub call_path_key: String,
    pub parent_call_path_key: Option<String>,
    pub parent_tool_call_id: String,
    pub agent_name: String,
    pub model: Option<String>,
    pub state: String,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub active_text: String,
    pub active_tool_name: Option<String>,
    pub active_tool_output: Option<String>,
    pub assistant_rounds: usize,
    pub tool_call_count: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub llm_calls: usize,
}

#[derive(Clone, Debug, Default)]
pub struct LivePreview {
    pub invocation: Option<Invocation>,
    pub segments: Vec<Arc<PreviewSegment>>,
    pub subagents: BTreeMap<String, LiveSubAgentRun>,
    pub subagent_order: Vec<String>,
    pub warning: Option<Arc<PreviewError>>,
    pub incomplete: bool,
    pub revision: u64,
}

impl LivePreview {
    pub fn apply_subagent(
        &mut self,
        envelope: &SubAgentEventEnvelope,
    ) -> Result<(), mf_chat::ChatError> {
        let mut parent_key: Option<String> = None;
        for depth in 1..=envelope.call_path.len() {
            let prefix = &envelope.call_path[..depth];
            let frame = &prefix[depth - 1];
            let key = call_path_key(prefix)?;
            if !self.subagents.contains_key(&key) {
                self.subagent_order.push(key.clone());
                self.subagents.insert(
                    key.clone(),
                    LiveSubAgentRun {
                        call_path: prefix.to_vec(),
                        call_path_key: key.clone(),
                        parent_call_path_key: parent_key.clone(),
                        parent_tool_call_id: frame.tool_call_id.clone(),
                        agent_name: frame.name.clone(),
                        model: None,
                        state: "running".into(),
                        started_at: None,
                        finished_at: None,
                        duration_ms: None,
                        error: None,
                        messages: Vec::new(),
                        active_text: String::new(),
                        active_tool_name: None,
                        active_tool_output: None,
                        assistant_rounds: 0,
                        tool_call_count: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        total_tokens: 0,
                        llm_calls: 0,
                    },
                );
            }
            parent_key = Some(key);
        }
        let leaf_key = parent_key.expect("validated non-empty call_path");
        let run = self
            .subagents
            .get_mut(&leaf_key)
            .expect("inserted leaf sub-agent run");
        match &envelope.event {
            SubAgentEvent::RunStarted { data } => {
                run.agent_name = data.agent_name.clone();
                if data.model.is_some() {
                    run.model = data.model.clone();
                }
                if data.started_at.is_some() {
                    run.started_at = data.started_at;
                }
                run.state = "running".into();
                run.error = None;
            }
            SubAgentEvent::Text { delta } => {
                run.active_text.push_str(&delta.text);
            }
            SubAgentEvent::ToolCall { delta } => {
                if let Some(name) = &delta.name {
                    run.active_tool_name = Some(name.clone());
                }
            }
            SubAgentEvent::ToolOutput { delta } => {
                run.active_tool_name = Some(delta.context.name.clone());
                run.active_tool_output = Some(delta.value.clone());
            }
            SubAgentEvent::Message { data } => {
                match &data.message {
                    ChatMessage::Assistant { tool_calls, .. } => {
                        run.assistant_rounds += 1;
                        run.tool_call_count += tool_calls.as_ref().map_or(0, Vec::len);
                    }
                    ChatMessage::ToolResult { .. } => {
                        run.active_tool_name = None;
                        run.active_tool_output = None;
                    }
                    _ => {}
                }
                run.active_text.clear();
                run.messages.push(data.message.clone());
            }
            SubAgentEvent::Usage { data } => {
                run.llm_calls += 1;
                if run.model.is_none() {
                    run.model = Some(data.usage.model.clone());
                }
                if let Some(usage) = &data.usage.usage {
                    let input = usage.get("input_tokens").copied().unwrap_or(0);
                    let output = usage.get("output_tokens").copied().unwrap_or(0);
                    let total = usage
                        .get("total_tokens")
                        .copied()
                        .unwrap_or(input.saturating_add(output));
                    run.input_tokens = run.input_tokens.saturating_add(input);
                    run.output_tokens = run.output_tokens.saturating_add(output);
                    run.total_tokens = run.total_tokens.saturating_add(total);
                }
            }
            SubAgentEvent::RunFinished { data } => {
                run.state = data.status.clone();
                run.error = data.error.clone();
                run.finished_at = data.finished_at;
                run.duration_ms = data
                    .duration_ms
                    .or_else(|| Some((data.finished_at? - run.started_at?).max(0)));
                if data.status == "succeeded" {
                    run.active_text.clear();
                    run.active_tool_name = None;
                    run.active_tool_output = None;
                }
            }
        }
        Ok(())
    }
}

// Only the runner owns a writer. Published frames and body handles are read-only.
#[derive(Default)]
pub struct Capture {
    pub frame: LivePreview,
    writer: Option<DraftWriter>,
    // The application Flow delivers receipts in emission order. Text/argument handles
    // refer to durable prefixes; replaceable output frames carry a bounded snapshot.
    pending: VecDeque<PreviewSegment>,
}

impl std::ops::Deref for Capture {
    type Target = LivePreview;
    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl Capture {
    pub fn begin(&mut self, db: &ChatDatabase, invocation: Invocation) {
        let (writer, warning) = match DraftWriter::open(db, invocation.clone()) {
            Ok(writer) => (Some(writer), None),
            Err(error) => (None, Some(Arc::new(error.into()))),
        };
        let revision = self.revision.saturating_add(1);
        self.writer = writer;
        self.pending.clear();
        self.frame = LivePreview {
            invocation: Some(invocation),
            warning,
            revision,
            ..Default::default()
        };
    }

    #[cfg(test)]
    pub fn apply(&mut self, event: mf_chat::PreviewEvent) -> Result<(), mf_chat::ChatError> {
        if self.invocation.as_ref() == Some(&event.invocation) {
            self.stage(std::slice::from_ref(&event.delta));
        }
        self.deliver(event)
    }

    pub fn deliver(&mut self, event: mf_chat::PreviewEvent) -> Result<(), mf_chat::ChatError> {
        if self.invocation.as_ref() != Some(&event.invocation) {
            return Ok(());
        }
        event.validate()?;
        if let PreviewDelta::SubAgent { delta } = &event.delta {
            self.frame.apply_subagent(delta)?;
            self.frame.revision = self.revision.saturating_add(1);
            return Ok(());
        }
        let Some(fragment) = event.delta.fragment() else {
            return Ok(());
        };
        let Some(segment) = self.pending.pop_front() else {
            return Ok(());
        };
        self.frame.revision = self.revision.saturating_add(1);
        if !segment.matches_receipt(&fragment)? {
            self.pending.clear();
            self.frame.warning = Some(Arc::new(ReceiptMismatchSnafu.build()));
            return Ok(());
        }
        let previous = self
            .frame
            .segments
            .iter_mut()
            .rev()
            .find(|old| old.same_stream(&fragment));
        if let Some(previous) = previous {
            *previous = Arc::new(segment);
        } else {
            self.frame.segments.push(Arc::new(segment));
        }
        Ok(())
    }

    pub fn stage(&mut self, deltas: &[mf_chat::PreviewDelta]) {
        if deltas.is_empty() || self.warning.is_some() {
            return;
        }
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        match writer.append(deltas) {
            Ok(segments) => self.pending.extend(segments),
            // Do not publish undurable content or fail the runner on a display error.
            Err(error) => self.warn(error),
        }
    }

    pub fn seal(&mut self) {
        if let Some(writer) = self.writer.take()
            && !(self.segments.is_empty() && self.pending.is_empty())
            && let Err(error) = writer.seal()
        {
            self.warn(error);
        }
    }

    fn warn(&mut self, error: mf_chat::ChatError) {
        self.frame.warning = Some(Arc::new(error.into()));
        self.frame.revision = self.revision.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{capture, preview_turn};
    use super::*;
    use mf_chat::{PreviewDelta, PreviewEvent, TextDelta, ToolCallDelta};

    fn event(invocation: &Invocation, delta: impl Into<PreviewDelta>) -> PreviewEvent {
        PreviewEvent {
            invocation: invocation.clone(),
            delta: delta.into(),
        }
    }

    fn text(invocation: &Invocation, model: &str, fragment: &str) -> PreviewEvent {
        event(
            invocation,
            TextDelta {
                text: fragment.into(),
                model_call_id: model.into(),
            },
        )
    }

    fn call(invocation: &Invocation, model: &str, index: u64, arguments: &str) -> PreviewEvent {
        event(
            invocation,
            ToolCallDelta {
                model_call_id: model.into(),
                index,
                arguments: arguments.into(),
                id: None,
                name: None,
            },
        )
    }

    #[test]
    fn same_call_output_receipts_cannot_publish_a_different_staged_snapshot() {
        let (_root, db, inv) = preview_turn();
        let mut preview = capture(&db, &inv);
        let event = |value: &str| {
            event(
                &inv,
                PreviewDelta::ToolOutput {
                    delta: mf_chat::ToolOutputUpdate {
                        context: mf_chat::ToolOutputContext {
                            model_call_id: "m".into(),
                            tool_call_id: "t".into(),
                            name: "bash".into(),
                        },
                        value: value.into(),
                    },
                },
            )
        };
        let first = event("before");
        let last = event("after");
        preview.stage(&[first.delta.clone(), last.delta.clone()]);
        preview.deliver(first.clone()).unwrap();
        assert_eq!(preview.segments[0].text.load().unwrap(), "before");
        preview.deliver(first).unwrap();
        assert!(matches!(
            preview.warning.as_deref(),
            Some(PreviewError::ReceiptMismatch)
        ));
        assert_eq!(preview.segments[0].text.load().unwrap(), "before");
    }

    #[test]
    fn previews_are_grouped_by_model_call_and_ignore_other_turns() {
        let (_root, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        for (model, fragment) in [("first", "one"), ("second", "two"), ("first", "-tail")] {
            preview.apply(text(&invocation, model, fragment)).unwrap();
        }
        preview
            .apply(text(&Invocation::new("session"), "third", "stale"))
            .unwrap();
        assert_eq!(preview.segments.len(), 2);
        assert_eq!(preview.segments[0].text.load().unwrap(), "one-tail");
        assert_eq!(preview.segments[1].text.load().unwrap(), "two");
    }

    #[test]
    fn interleaved_tool_arguments_keep_their_raw_text_and_model_part_identity() {
        let (_root, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        for event in [
            text(&invocation, "first", "Preamble"),
            event(
                &invocation,
                ToolCallDelta {
                    model_call_id: "first".into(),
                    index: 0,
                    arguments: "{ \"query\":".into(),
                    id: Some("first-call".into()),
                    name: Some("lookup".into()),
                },
            ),
            call(&invocation, "first", 1, "{}"),
            call(&invocation, "second", 0, "[]"),
            call(&Invocation::new("session"), "first", 0, "ignored"),
            call(&invocation, "first", 0, " \"a\" }"),
        ] {
            preview.apply(event).unwrap();
        }

        assert_eq!(
            preview
                .segments
                .iter()
                .map(|segment| segment.text.load().unwrap())
                .collect::<Vec<_>>(),
            ["Preamble", "{ \"query\": \"a\" }", "{}", "[]"]
        );
        let tool = preview.segments[1].tool.as_ref().unwrap();
        assert_eq!(tool.id.as_deref(), Some("first-call"));
        assert_eq!(tool.name.as_deref(), Some("lookup"));
    }

    #[test]
    fn long_turns_keep_every_segment_and_complete_utf8_payloads() {
        let (_root, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        let answer = "é".repeat(70 * 1024);
        let argument = "ü".repeat(5 * 1024);
        preview.apply(text(&invocation, "model", &answer)).unwrap();
        for index in 0..40 {
            preview
                .apply(call(&invocation, "model", index, &argument))
                .unwrap();
        }
        let first = preview.clone();
        preview
            .apply(call(&invocation, "model", 0, "-end"))
            .unwrap();
        preview.apply(text(&invocation, "last", "Done")).unwrap();

        assert_eq!(preview.segments.len(), 42);
        assert_eq!(preview.segments[0].text.load().unwrap(), answer);
        let updated = format!("{argument}-end");
        for (index, segment) in preview.segments[1..41].iter().enumerate() {
            assert_eq!(segment.tool.as_ref().unwrap().index, index as u64);
            assert_eq!(
                &segment.text.load().unwrap(),
                if index == 0 { &updated } else { &argument }
            );
        }
        assert_eq!(preview.segments[41].text.load().unwrap(), "Done");
        assert_eq!(first.segments.len(), 41);
        assert_eq!(first.segments[1].text.load().unwrap(), argument);
    }

    #[test]
    fn a_rejected_draft_write_is_visible_but_does_not_reject_delivery() {
        let (_root, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        preview.apply(text(&invocation, "model", "prefix")).unwrap();
        db.fail_turn(invocation.clone(), "cancelled", "stopped")
            .unwrap();
        preview.apply(text(&invocation, "model", "more")).unwrap();
        let Some(PreviewError::Storage { source }) = preview.warning.as_deref() else {
            panic!("expected a storage warning");
        };
        assert!(matches!(source, mf_chat::ChatError::Conflict { id } if id == &invocation.call_id));
        let revision = preview.revision;
        preview
            .apply(text(&invocation, "model", "after failure"))
            .unwrap();
        assert_eq!(preview.revision, revision);
        assert_eq!(preview.segments[0].text.load().unwrap(), "prefix");
        preview.begin(&db, Invocation::new("another session"));
        assert!(preview.warning.is_none());
        assert!(preview.segments.is_empty());
    }

    #[test]
    fn a_failed_draft_open_keeps_the_database_error_in_the_published_frame() {
        let (_root, db, invocation) = preview_turn();
        std::fs::remove_file(db.path()).unwrap();
        std::fs::create_dir(db.path()).unwrap();
        let mut capture = capture(&db, &invocation);
        capture
            .apply(text(&invocation, "model", "not stored"))
            .unwrap();
        let frame = capture.frame.clone();
        drop(capture);
        let warning = frame.warning.as_deref().unwrap();
        assert!(matches!(warning, PreviewError::Storage {
            source: mf_chat::ChatError::Connect { path, .. }
        } if path == db.path()));
        assert!(std::error::Error::source(warning).is_some());
        assert!(frame.segments.is_empty());
    }

    #[test]
    fn only_matching_application_receipts_publish_staged_handles_even_after_settlement() {
        let (_root, db, invocation) = preview_turn();
        let mut capture = capture(&db, &invocation);
        let a = text(&invocation, "model", "A");
        let b = call(&invocation, "model", 0, "B");
        capture.stage(&[a.delta.clone(), b.delta.clone()]);
        capture
            .deliver(text(&Invocation::new("other"), "model", "A"))
            .unwrap();
        assert!(capture.frame.segments.is_empty());
        capture.seal();
        db.complete_turn(invocation, mf_chat::ConversationResult::assistant("final"))
            .unwrap();
        capture.deliver(a).unwrap();
        assert_eq!(capture.frame.segments.len(), 1);
        assert_eq!(capture.frame.segments[0].text.load().unwrap(), "A");
        capture.deliver(b).unwrap();
        assert_eq!(capture.frame.segments[1].text.load().unwrap(), "B");
    }

    #[test]
    fn inconsistent_receipts_never_publish_another_parts_body() {
        let (_root, db, invocation) = preview_turn();
        let mut capture = capture(&db, &invocation);
        capture.stage(&[call(&invocation, "first", 1, "other").delta]);
        capture
            .deliver(call(&invocation, "first", 2, "not staged"))
            .unwrap();
        let warning = capture.warning.as_deref().unwrap();
        assert!(matches!(warning, PreviewError::ReceiptMismatch));
        assert_eq!(
            warning.to_string(),
            "application preview does not match the staged draft"
        );
        assert!(capture.segments.is_empty());
    }

    #[test]
    fn long_identities_and_late_hints_do_not_drop_or_merge_calls() {
        let (_root, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        let prefix = "m".repeat(256);
        let model = format!("{prefix}-first");
        let other = format!("{prefix}-second");
        let id = "i".repeat(300);
        let name = "n".repeat(300);
        preview
            .apply(call(&invocation, &model, 0, "first"))
            .unwrap();
        preview
            .apply(call(&invocation, &other, 0, "second"))
            .unwrap();
        preview
            .apply(event(
                &invocation,
                ToolCallDelta {
                    model_call_id: model.clone(),
                    index: 0,
                    arguments: String::new(),
                    id: Some(id.clone()),
                    name: Some(name.clone()),
                },
            ))
            .unwrap();
        assert_eq!(preview.segments.len(), 2);
        let first = &preview.segments[0];
        assert_eq!(first.model_call_id, model);
        assert_eq!(first.text.load().unwrap(), "first");
        let tool = first.tool.as_ref().unwrap();
        assert_eq!(tool.id.as_ref(), Some(&id));
        assert_eq!(tool.name.as_ref(), Some(&name));
        assert_eq!(preview.segments[1].model_call_id, other);
        assert_eq!(preview.segments[1].text.load().unwrap(), "second");
        assert!(preview.segments[1].tool.as_ref().unwrap().id.is_none());
    }

    #[test]
    fn subagent_preview_tracks_streaming_messages_usages_and_finish() {
        let (_dir, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        let frame = AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "tc-sub".into(),
            name: "worker".into(),
        };
        let key = call_path_key(std::slice::from_ref(&frame)).unwrap();
        let send = |preview: &mut Capture, ev: SubAgentEvent| {
            preview
                .apply(event(
                    &invocation,
                    SubAgentEventEnvelope {
                        call_path: vec![frame.clone()],
                        event: ev,
                    },
                ))
                .unwrap();
        };

        send(
            &mut preview,
            SubAgentEvent::RunStarted {
                data: mf_chat::SubAgentRunStarted {
                    agent_name: "worker".into(),
                    model: Some("sub-model".into()),
                    started_at: Some(1_000),
                },
            },
        );
        send(
            &mut preview,
            SubAgentEvent::Text {
                delta: TextDelta {
                    model_call_id: "sub-m1".into(),
                    text: "working...".into(),
                },
            },
        );
        send(
            &mut preview,
            SubAgentEvent::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "sub-m1".into(),
                    index: 0,
                    arguments: "{\"x\":1}".into(),
                    id: Some("tc-leaf".into()),
                    name: Some("calc".into()),
                },
            },
        );
        send(
            &mut preview,
            SubAgentEvent::ToolOutput {
                delta: mf_chat::ToolOutputUpdate {
                    context: mf_chat::ToolOutputContext {
                        model_call_id: "sub-m1".into(),
                        tool_call_id: "tc-leaf".into(),
                        name: "calc".into(),
                    },
                    value: "step 1".into(),
                },
            },
        );
        assert_eq!(preview.subagents[&key].active_text, "working...");
        assert_eq!(
            preview.subagents[&key].active_tool_name.as_deref(),
            Some("calc")
        );
        assert_eq!(
            preview.subagents[&key].active_tool_output.as_deref(),
            Some("step 1")
        );

        send(
            &mut preview,
            SubAgentEvent::Message {
                data: mf_chat::SubAgentMessageCommitted {
                    message: serde_json::from_value(serde_json::json!({
                        "role": "assistant",
                        "content": "calling calc",
                        "tool_calls": [{"id": "tc-leaf", "name": "calc", "arguments": {"x": 1}}]
                    }))
                    .unwrap(),
                },
            },
        );
        send(
            &mut preview,
            SubAgentEvent::Message {
                data: mf_chat::SubAgentMessageCommitted {
                    message: ChatMessage::ToolResult {
                        tool_call_id: "tc-leaf".into(),
                        content: "2".into(),
                        metadata: None,
                    },
                },
            },
        );
        assert!(preview.subagents[&key].active_text.is_empty());
        assert!(preview.subagents[&key].active_tool_name.is_none());
        assert_eq!(preview.subagents[&key].assistant_rounds, 1);
        assert_eq!(preview.subagents[&key].tool_call_count, 1);

        send(
            &mut preview,
            SubAgentEvent::Usage {
                data: mf_chat::SubAgentUsageRecorded {
                    usage: serde_json::from_value(serde_json::json!({
                        "call_id": "sub-m1",
                        "model": "sub-model",
                        "usage": {"input_tokens": 100, "output_tokens": 25}
                    }))
                    .unwrap(),
                },
            },
        );
        assert_eq!(preview.subagents[&key].input_tokens, 100);
        assert_eq!(preview.subagents[&key].output_tokens, 25);
        assert_eq!(preview.subagents[&key].total_tokens, 125);

        send(
            &mut preview,
            SubAgentEvent::RunFinished {
                data: mf_chat::SubAgentRunFinished {
                    status: "succeeded".into(),
                    error: None,
                    finished_at: Some(2_500),
                    duration_ms: None,
                },
            },
        );
        assert_eq!(preview.subagents[&key].state, "succeeded");
        assert_eq!(preview.subagents[&key].duration_ms, Some(1_500));
    }
}
