//! How the terminal and browser chat surfaces describe model-call performance.

use crate::{CallUsage, UsageSummary};

/// Below this many terminal cells a footer drops end-to-end throughput.
pub const FULL_FOOTER_COLUMNS: u16 = 60;

/// The conversation calls of a turn; title and compaction calls are not its throughput.
pub fn conversation_calls(calls: &[CallUsage]) -> Vec<CallUsage> {
    calls
        .iter()
        .filter(|call| {
            call.attribution
                .as_ref()
                .and_then(|attribution| attribution.purpose.as_deref())
                .is_none_or(|purpose| purpose == "conversation")
        })
        .cloned()
        .collect()
}

/// The persisted call facts of one turn, with rates weighted by the calls that reported them.
pub struct CallSummary {
    calls: Vec<CallUsage>,
    summary: Option<UsageSummary>,
}

impl CallSummary {
    pub fn conversation(calls: &[CallUsage]) -> Self {
        Self::of(conversation_calls(calls))
    }

    /// An invalid measurement must not hide the turn; its rates then show as unknown.
    pub fn of(calls: Vec<CallUsage>) -> Self {
        let summary = (!calls.is_empty())
            .then(|| UsageSummary::from_calls(&calls).ok())
            .flatten();
        Self { calls, summary }
    }

    pub fn calls(&self) -> usize {
        self.calls.len()
    }

    /// Only a turn with exactly one conversation call has an unambiguous model.
    pub fn model(&self) -> Option<&str> {
        (self.calls.len() == 1).then(|| self.calls[0].model.as_str())
    }

    pub fn first_token_ms(&self) -> Option<f64> {
        self.summary.as_ref()?.performance.first_token.mean_ms
    }

    pub fn generation_tps(&self) -> Option<f64> {
        self.summary
            .as_ref()?
            .performance
            .generation
            .tokens_per_second
    }

    pub fn end_to_end_tps(&self) -> Option<f64> {
        self.summary
            .as_ref()?
            .performance
            .end_to_end
            .tokens_per_second
    }

    /// The two-line form used by node cards.
    pub fn card_lines(&self) -> [String; 2] {
        let prefix = if self.calls() > 1 { "Avg FTT" } else { "FTT" };
        [
            format!("{prefix} {}", latency(self.first_token_ms())),
            format!(
                "Gen {} | E2E {} tok/s",
                rate(self.generation_tps()),
                rate(self.end_to_end_tps())
            ),
        ]
    }

    /// The footer at `columns` terminal cells.
    pub fn line(&self, columns: u16) -> String {
        let prefix = if self.calls() > 1 { "Avg FTT" } else { "FTT" };
        let latency = format!("{prefix} {}", latency(self.first_token_ms()));
        if columns < FULL_FOOTER_COLUMNS {
            // Narrow views prioritize latency and generation throughput; see `docs/chat.md`.
            format!("{latency} · Gen {} tok/s", rate(self.generation_tps()))
        } else {
            format!(
                "{latency} · Gen {} | E2E {} tok/s",
                rate(self.generation_tps()),
                rate(self.end_to_end_tps())
            )
        }
    }
}

/// The two-line form used by node cards.
pub fn card_lines(calls: &[CallUsage]) -> [String; 2] {
    CallSummary::of(calls.to_vec()).card_lines()
}

pub fn footer(calls: &[CallUsage], columns: u16) -> String {
    CallSummary::of(calls.to_vec()).line(columns)
}

pub fn latency(value: Option<f64>) -> String {
    value.map_or_else(
        || "—".into(),
        |ms| {
            if ms < 1000.0 {
                format!("{ms:.0}ms")
            } else {
                format!("{:.2}s", ms / 1000.0)
            }
        },
    )
}

fn rate(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, elapsed: i64, first: Option<i64>, tokens: Option<i64>) -> CallUsage {
        serde_json::from_value(serde_json::json!({
            "call_id": id, "model": "fixture", "timing": {"elapsed_us": elapsed, "first_token_us": first},
            "usage": tokens.map(|tokens| serde_json::json!({"output_tokens": tokens, "total_tokens": tokens}))
        }))
        .unwrap()
    }

    #[test]
    fn footer_weights_rates_and_drops_end_to_end_when_narrow() {
        let calls = vec![
            call("a", 2_000_000, Some(500_000), Some(100)),
            call("b", 4_000_000, Some(1_000_000), Some(100)),
            call("c", 1_000_000, None, Some(60)),
        ];
        assert_eq!(
            card_lines(&calls),
            ["Avg FTT 750ms", "Gen 44.4 | E2E 37.1 tok/s"]
        );
        let summary = CallSummary::of(calls.clone());
        assert_eq!(summary.model(), None);
        assert_eq!(
            summary.line(45),
            "Avg FTT 750ms · Gen 44.4 tok/s".to_owned()
        );
        assert_eq!(
            summary.line(60),
            "Avg FTT 750ms · Gen 44.4 | E2E 37.1 tok/s"
        );
    }

    #[test]
    fn unknown_failed_unary_and_zero_windows_are_not_estimated() {
        let summary = CallSummary::of(vec![]);
        assert_eq!(summary.calls(), 0);
        assert_eq!(summary.line(90), "FTT — · Gen — | E2E — tok/s");
        let unary = CallSummary::of(vec![call("unary", 1_000_000, None, Some(0))]);
        assert_eq!(unary.line(90), "FTT — · Gen — | E2E 0.0 tok/s");
        assert_eq!(unary.model(), Some("fixture"));
        let mut failed = call("failed", 2_000_000, Some(500_000), Some(100));
        failed.error = Some("provider failed".into());
        let failed = CallSummary::of(vec![failed]);
        assert_eq!(failed.line(90), "FTT 500ms · Gen — | E2E — tok/s");
        let sparse = CallSummary::of(vec![call("sparse", 2_000_000, Some(1_000_000), None)]);
        assert_eq!(sparse.line(90), "FTT 1.00s · Gen — | E2E — tok/s");
    }

    #[test]
    fn conversation_summary_excludes_title_and_other_explicit_purposes() {
        let mut title = call("title", 100, Some(10), Some(10));
        title.attribution = Some(mfn_llm::UsageAttribution {
            purpose: Some("title".into()),
            profile: None,
        });
        let answer = call("answer", 2_000_000, Some(500_000), Some(100));
        let summary = CallSummary::conversation(&[title, answer]);
        assert_eq!(summary.calls(), 1);
        assert_eq!(summary.model(), Some("fixture"));
    }
}
