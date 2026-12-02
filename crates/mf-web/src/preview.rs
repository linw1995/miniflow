use mf_chat::{PreviewConsumer, PreviewDelta};
use mf_web_protocol::PreviewBlock;
use std::sync::{Arc, Mutex};

const MAX_BYTES: usize = 256 * 1024;
const MAX_BLOCKS: usize = 64;

pub struct LivePreview(Arc<Mutex<TurnPreview>>);

impl LivePreview {
    /// Fold deltas on delivery: a slow browser samples the latest bounded state, not a queue
    /// that can fill with older fragments. Neither rendering nor I/O holds the buffer lock.
    pub fn subscribe() -> (PreviewConsumer, Self) {
        let state = Arc::new(Mutex::new(TurnPreview::default()));
        let writer = Arc::clone(&state);
        let consumer = PreviewConsumer::new(move |event, _| {
            writer.lock().unwrap().push(event.delta);
            Ok(())
        });
        (consumer, Self(state))
    }

    pub fn blocks(&self) -> Vec<PreviewBlock> {
        self.0.lock().unwrap().blocks()
    }
}

/// First-seen order gives each stream a stable position within the turn.
#[derive(Default)]
pub struct TurnPreview {
    entries: Vec<Entry>,
    used: usize,
}

#[derive(PartialEq)]
enum Part {
    Text,
    Arguments(u64),
    Output(String),
}

struct Entry {
    model: String,
    part: Part,
    name: Option<String>,
    body: String,
    snapshot_budget: usize,
}

impl TurnPreview {
    pub fn push(&mut self, delta: PreviewDelta) {
        let (model, part, name, fragment) = match delta {
            PreviewDelta::Text { delta } => (delta.model_call_id, Part::Text, None, delta.text),
            PreviewDelta::ToolCall { delta } => (
                delta.model_call_id,
                Part::Arguments(delta.index),
                delta.name,
                delta.arguments,
            ),
            PreviewDelta::ToolOutput { delta } => (
                delta.context.model_call_id,
                Part::Output(delta.context.tool_call_id),
                Some(delta.context.name),
                delta.value,
            ),
        };
        let entry = match self
            .entries
            .iter()
            .position(|e| e.model == model && e.part == part)
        {
            Some(i) => &mut self.entries[i],
            None => {
                let key_bytes = model.len()
                    + match &part {
                        Part::Output(id) => id.len(),
                        _ => 0,
                    };
                if self.entries.len() == MAX_BLOCKS || key_bytes >= MAX_BYTES - self.used {
                    return;
                }
                self.used += key_bytes;
                self.entries.push_mut(Entry {
                    model,
                    part,
                    name: None,
                    body: String::new(),
                    snapshot_budget: 0,
                })
            }
        };
        if entry.name.is_none()
            && let Some(name) = name
            && name.len() <= MAX_BYTES - self.used
        {
            self.used += name.len();
            entry.name = Some(name);
        }
        // A replacement reuses its high-water reservation. The overall budget never
        // reopens: no later fragment can append past a clipped UTF-8 suffix.
        let room = MAX_BYTES - self.used;
        let take = if matches!(entry.part, Part::Output(_)) {
            entry.body.clear();
            let take = fragment.len().min(entry.snapshot_budget + room);
            let growth = take.saturating_sub(entry.snapshot_budget);
            self.used += growth;
            entry.snapshot_budget += growth;
            take
        } else {
            let take = fragment.len().min(room);
            self.used += take;
            take
        };
        entry
            .body
            .push_str(&fragment[..fragment.floor_char_boundary(take)]);
    }

    pub fn blocks(&self) -> Vec<PreviewBlock> {
        self.entries
            .iter()
            .map(|entry| match entry.part {
                Part::Text => PreviewBlock::Text {
                    text: entry.body.clone(),
                },
                Part::Arguments(_) => PreviewBlock::ToolCall {
                    name: entry.name.clone(),
                    arguments: entry.body.clone(),
                },
                Part::Output(_) => PreviewBlock::ToolOutput {
                    name: entry.name.clone(),
                    output: entry.body.clone(),
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_chat::{TextDelta, ToolCallDelta, ToolOutputContext, ToolOutputUpdate};

    fn text(model: &str, fragment: &str) -> PreviewDelta {
        TextDelta {
            model_call_id: model.into(),
            text: fragment.into(),
        }
        .into()
    }

    fn call(model: &str, index: u64, name: Option<&str>, arguments: &str) -> PreviewDelta {
        ToolCallDelta {
            model_call_id: model.into(),
            index,
            name: name.map(Into::into),
            id: None,
            arguments: arguments.into(),
        }
        .into()
    }

    fn output(model: &str, id: &str, value: &str) -> PreviewDelta {
        PreviewDelta::ToolOutput {
            delta: ToolOutputUpdate {
                context: ToolOutputContext {
                    model_call_id: model.into(),
                    tool_call_id: id.into(),
                    name: "lookup".into(),
                },
                value: value.into(),
            },
        }
    }

    #[test]
    fn interleaved_text_arguments_and_snapshots_keep_their_own_identity_and_position() {
        let mut preview = TurnPreview::default();
        for delta in [
            text("z", "First"),
            call("z", 0, None, "{"),
            call("z", 1, Some("other"), "[]"),
            output("z", "id", "snapshot"),
            text("a", "Next"),
            call("a", 0, None, "42"),
            output("a", "id", "independent"),
            text("z", " continued"),
            call("z", 0, Some("lookup"), "}"),
            output("z", "id", "replacement"),
        ] {
            preview.push(delta);
        }
        assert_eq!(
            preview.blocks(),
            [
                PreviewBlock::Text {
                    text: "First continued".into()
                },
                PreviewBlock::ToolCall {
                    name: Some("lookup".into()),
                    arguments: "{}".into()
                },
                PreviewBlock::ToolCall {
                    name: Some("other".into()),
                    arguments: "[]".into()
                },
                PreviewBlock::ToolOutput {
                    name: Some("lookup".into()),
                    output: "replacement".into()
                },
                PreviewBlock::Text {
                    text: "Next".into()
                },
                PreviewBlock::ToolCall {
                    name: None,
                    arguments: "42".into()
                },
                PreviewBlock::ToolOutput {
                    name: Some("lookup".into()),
                    output: "independent".into()
                },
            ]
        );
    }

    #[test]
    fn a_full_preview_never_evicts_text_or_appends_after_a_split_codepoint() {
        let mut preview = TurnPreview::default();
        preview.push(text(&"x".repeat(MAX_BYTES), "ignored"));
        let first = "x".repeat(MAX_BYTES - 5);
        preview.push(text("a", &first));
        preview.push(call("b", 0, None, "ok\u{1f30d}"));
        preview.push(call("b", 0, Some("late name"), "!"));
        preview.push(text("a", "!"));
        assert_eq!(
            preview.blocks(),
            [
                PreviewBlock::Text { text: first },
                PreviewBlock::ToolCall {
                    name: None,
                    arguments: "ok".into()
                },
            ]
        );

        let mut preview = TurnPreview::default();
        for id in 0..=MAX_BLOCKS {
            preview.push(text(&id.to_string(), "x"));
        }
        preview.push(text("0", "y"));
        assert_eq!(preview.blocks().len(), MAX_BLOCKS);
        assert_eq!(
            preview.blocks()[0],
            PreviewBlock::Text { text: "xy".into() }
        );
    }

    #[test]
    fn output_only_streams_replace_within_the_cap_even_when_it_is_full() {
        let mut preview = TurnPreview::default();
        preview.push(output("m", "id", "12345"));
        preview.push(text("other", &"x".repeat(MAX_BYTES)));
        preview.push(output("m", "id", "a"));
        preview.push(output("m", "id", "abcd\u{1f30d}"));
        assert_eq!(
            preview.blocks()[0],
            PreviewBlock::ToolOutput {
                name: Some("lookup".into()),
                output: "abcd".into(),
            }
        );
        assert_eq!(preview.used, MAX_BYTES);
        assert_eq!(
            preview.entries[1].body.len(),
            MAX_BYTES - "midlookup12345other".len()
        );
    }
}
