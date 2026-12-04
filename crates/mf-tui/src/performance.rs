//! Shared presentation of persisted and observed model call facts.

use crate::{receiver::ObservationReader, state::NodeObservation};
use mf_chat::{CallUsage, UsageSummary};

pub fn node_calls(reader: &ObservationReader, node: &NodeObservation) -> Vec<CallUsage> {
    let Some((trace, span)) = &node.correlation else {
        return vec![];
    };
    let data = reader.span_data(trace, span);
    let mut usages: Vec<CallUsage> = data
        .node
        .as_ref()
        .and_then(|node| node.outputs.get("usages"))
        .and_then(|value| serde_json::to_value(value).ok())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    if usages.is_empty() {
        usages = reader.calls_for_span(trace, span);
    }
    reader.apply_call_timings(&mut usages);
    usages
}

pub use mf_chat::performance::{card_lines, conversation_calls, footer, latency};

pub fn details(calls: &[CallUsage]) -> String {
    let [first, rates] = card_lines(calls);
    let mut text = format!(
        "{first}\n{rates}\nFTT: request to the first nonempty text or tool-call delta.\nGen: output tokens / (request time - FTT).\nE2E: output tokens / request time.\nRates use provider output counts; unknown values are —.\nMultiple calls use mean FTT and weighted rates.\n"
    );
    if let Ok(summary) = UsageSummary::from_calls(calls) {
        text.push_str(&format!(
            "Rate coverage: Gen {}/{}, E2E {}/{} calls\n",
            summary.performance.generation.reported_calls,
            calls.len(),
            summary.performance.end_to_end.reported_calls,
            calls.len()
        ));
    }
    for call in calls {
        // Model and attribution labels are untrusted provider/workflow text.
        let clean = |text: &str| text.chars().filter(|c| !c.is_control()).collect::<String>();
        let purpose = call
            .attribution
            .as_ref()
            .and_then(|a| a.purpose.as_deref())
            .unwrap_or("unspecified");
        let [first, rates] = card_lines(std::slice::from_ref(call));
        let tokens = |name| {
            call.usage
                .as_ref()
                .and_then(|usage| usage.get(name))
                .map_or_else(|| "—".into(), ToString::to_string)
        };
        let elapsed = latency(
            call.timing
                .as_ref()
                .filter(|timing| timing.is_valid())
                .map(|timing| timing.elapsed_us as f64 / 1000.0),
        );
        text.push_str(&format!(
            "Call {}: {} / {}{}\nTokens: in {} / out {} | Request {elapsed}\n{first}\n{rates}\n",
            clean(&call.call_id),
            clean(&call.model),
            clean(purpose),
            if call.error.is_some() {
                " [failed]"
            } else {
                ""
            },
            tokens("input_tokens"),
            tokens("output_tokens"),
        ));
    }
    text
}
