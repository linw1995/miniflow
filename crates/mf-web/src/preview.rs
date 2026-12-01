use mf_chat::TextDelta;

const MAX_BYTES: usize = 256 * 1024;
const MAX_CALLS: usize = 64;

/// First-seen order gives each call a stable Markdown block, even if calls interleave.
#[derive(Default)]
pub struct AnswerPreview {
    calls: Vec<(String, String)>,
    used: usize,
}

impl AnswerPreview {
    pub fn push(&mut self, delta: TextDelta) {
        let remaining = MAX_BYTES - self.used;
        if remaining == 0 {
            return;
        }
        let existing = self
            .calls
            .iter()
            .position(|(id, _)| *id == delta.model_call_id);
        let room = match existing {
            None if self.calls.len() == MAX_CALLS || delta.model_call_id.len() >= remaining => {
                return;
            }
            None => remaining - delta.model_call_id.len(),
            Some(_) => remaining,
        };
        let take = room.min(delta.text.len());
        // Charge a clipped UTF-8 suffix too: later fragments must not append after a gap.
        self.used = MAX_BYTES - (room - take);
        let fragment = &delta.text[..delta.text.floor_char_boundary(take)];
        if !fragment.is_empty() {
            if let Some(index) = existing {
                self.calls[index].1.push_str(fragment);
            } else {
                self.calls.push((delta.model_call_id, fragment.to_owned()));
            }
        }
    }

    pub fn texts(&self) -> Vec<String> {
        self.calls.iter().map(|(_, text)| text.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(preview: &mut AnswerPreview, call: &str, text: &str) {
        preview.push(TextDelta {
            model_call_id: call.into(),
            text: text.into(),
        });
    }

    #[test]
    fn interleaved_calls_keep_their_first_position_and_own_prefix() {
        let mut preview = AnswerPreview::default();
        push(&mut preview, "z", "First");
        push(&mut preview, "a", "Second");
        assert_eq!(preview.texts(), ["First", "Second"]);
        push(&mut preview, "z", " continued");
        assert_eq!(preview.texts(), ["First continued", "Second"]);
    }

    #[test]
    fn a_full_preview_never_evicts_text_or_appends_after_a_split_codepoint() {
        let mut preview = AnswerPreview::default();
        push(&mut preview, &"x".repeat(MAX_BYTES), "ignored");
        let first = "x".repeat(MAX_BYTES - 5);
        push(&mut preview, "a", &first);
        push(&mut preview, "b", "ok\u{1f30d}");
        push(&mut preview, "a", "!");
        assert_eq!(preview.texts(), [first, "ok".into()]);

        let mut preview = AnswerPreview::default();
        for id in 0..=MAX_CALLS {
            push(&mut preview, &id.to_string(), "x");
        }
        push(&mut preview, "0", "y");
        let parts = preview.texts();
        assert_eq!(parts.len(), MAX_CALLS);
        assert_eq!(parts[0], "xy");
    }
}
