//! Projects nested sub-agent activity directly from existing runtime telemetry and snapshots.
//!
//! No extra workflow nodes or custom stream ports are required: any routed tool invocation that
//! executes one or more nested `builtin.llm` calls is automatically promoted to a sub-agent run
//! with its exact nested `call_path`, streaming previews, committed rounds, tool results,
//! per-call usage/timing, and terminal status.

use crate::{
    AgentCallFrame, CallUsage, ChatMessage, SubAgentEvent, SubAgentEventEnvelope,
    SubAgentMessageCommitted, SubAgentRunFinished, SubAgentRunStarted, SubAgentUsageRecorded,
    TextDelta, ToolCallDelta, ToolOutputContext, ToolOutputUpdate, call_events::CallEventCollector,
    preview::MAX_TOOL_OUTPUT_BYTES,
};
use mf_runtime::{NodeSnapshot, SnapshotOutcome, ValueRef};
use mf_telemetry::{
    event::{LoopPathEntry, validate_path},
    events::EventRecord,
};
use opentelemetry::{Context, ContextGuard};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

type EmitEnvelope = dyn Fn(SubAgentEventEnvelope) + Send + Sync;

struct ToolBinding {
    scope: Vec<LoopPathEntry>,
    parent_scope: Option<Vec<LoopPathEntry>>,
    frame: AgentCallFrame,
    call_path: Vec<AgentCallFrame>,
    started_at_ms: i64,
    started_instant: Instant,
    first_llm_started_ns: Option<u64>,
    last_llm_finished_ns: Option<u64>,
    model: Option<String>,
    promoted: bool,
    finished: bool,
    last_llm_call_id: Option<String>,
    last_error: Option<String>,
    emitted_tool_results: BTreeSet<String>,
}

#[derive(Default)]
struct ObserverState {
    bindings: BTreeMap<Vec<LoopPathEntry>, ToolBinding>,
    call_events: CallEventCollector,
    subagent_call_scopes: BTreeMap<String, Vec<LoopPathEntry>>,
    seen_llm_completions: BTreeSet<String>,
}

/// Invocation-local observer that projects nested sub-agent events from existing
/// runtime `SnapshotEvent` and `mfn_llm` `EventRecord` observations.
pub struct SubAgentObserver {
    state: Mutex<ObserverState>,
    emit: Arc<EmitEnvelope>,
}

impl SubAgentObserver {
    pub fn new(emit: impl Fn(SubAgentEventEnvelope) + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::default(),
            emit: Arc::new(emit),
        }
    }

    /// Attaches this observer to the active OpenTelemetry context and its descendants.
    pub fn enter(observer: Arc<Self>) -> ContextGuard {
        Context::current().with_value(observer).attach()
    }

    /// Returns the observer attached to the active OpenTelemetry context, if any.
    pub fn current() -> Option<Arc<Self>> {
        Context::current().get::<Arc<Self>>().cloned()
    }

    fn deliver(&self, envelopes: Vec<SubAgentEventEnvelope>) {
        for envelope in envelopes {
            if envelope.validate().is_ok() {
                (self.emit)(envelope);
            }
        }
    }

    /// Observes a single node snapshot from either in-process execution or OTLP loopback.
    pub fn observe_snapshot(&self, scope: &[LoopPathEntry], snapshot: &NodeSnapshot) {
        if validate_path(scope).is_err() {
            return;
        }
        let mut emitted = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .expect("sub-agent observer state was not poisoned");

            // 1. Bind routed tool-call scopes from any node receiving `call: {id, name, arguments}`.
            if matches!(
                snapshot.outcome,
                SnapshotOutcome::Started | SnapshotOutcome::Succeeded
            ) {
                observe_tool_binding(&mut state, scope, &snapshot.inputs);
            }

            match snapshot.outcome {
                SnapshotOutcome::Emitted => {
                    observe_emitted_snapshot(&mut state, scope, &snapshot.outputs, &mut emitted);
                }
                SnapshotOutcome::Succeeded => {
                    observe_llm_completion(&mut state, scope, &snapshot.outputs, &mut emitted);
                    observe_router_completion(
                        &mut state,
                        scope,
                        &snapshot.inputs,
                        &snapshot.outputs,
                        &mut emitted,
                    );
                    observe_tool_result_completion(
                        &mut state,
                        scope,
                        &snapshot.inputs,
                        &snapshot.outputs,
                        &mut emitted,
                    );
                    observe_review_approval_completion(
                        &mut state,
                        scope,
                        &snapshot.outputs,
                        &mut emitted,
                    );
                }
                SnapshotOutcome::Failed => {
                    if let Some(binding) = state.bindings.get(scope)
                        && binding.promoted
                        && !binding.finished
                    {
                        finish_binding(
                            &mut state.bindings,
                            scope,
                            "failed",
                            snapshot.error.as_deref().map(ToOwned::to_owned),
                            &mut emitted,
                        );
                    } else if let Some(enclosing) = deepest_enclosing_scope(&state.bindings, scope)
                        && let Some(binding) = state.bindings.get_mut(&enclosing)
                        && let Some(error) = &snapshot.error
                    {
                        binding.last_error = Some(error.to_string());
                    }
                }
                SnapshotOutcome::Started | SnapshotOutcome::Skipped => {}
            }
        }
        self.deliver(emitted);
    }

    /// Observes `mfn_llm` request lifecycle events (`llm.request.*`) for nested model calls.
    /// Returns `true` when the event belongs to a nested sub-agent call so parent turn trackers
    /// (such as root compaction indicators) can ignore sub-agent activity.
    pub fn observe_call_event(&self, event: &EventRecord) -> bool {
        if !CallEventCollector::recognizes(&event.name) || event.time_unix_nano == 0 {
            return false;
        }
        let Some(call_id) = event
            .body
            .get("call_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(ToOwned::to_owned)
        else {
            return false;
        };

        let mut emitted = Vec::new();
        let is_subagent = {
            let mut state = self
                .state
                .lock()
                .expect("sub-agent observer state was not poisoned");
            let _ = state.call_events.observe(event);
            match event.name.as_str() {
                mfn_llm::REQUEST_STARTED_EVENT => {
                    if let Ok(facts) =
                        serde_json::from_value::<mfn_llm::CallUsage>(event.body.clone())
                        && let Some(node) = &facts.node
                        && let Some(enclosing) =
                            deepest_enclosing_scope_for_usage(&state.bindings, &node.path)
                    {
                        let is_compaction = facts
                            .attribution
                            .as_ref()
                            .and_then(|a| a.purpose.as_deref())
                            == Some("compaction");
                        promote_binding(
                            &mut state.bindings,
                            &enclosing,
                            Some(facts.model.clone()),
                            facts.started_at,
                            &mut emitted,
                        );
                        if let Some(binding) = state.bindings.get_mut(&enclosing) {
                            if !is_compaction {
                                binding.last_llm_call_id = Some(call_id.clone());
                            }
                            binding
                                .first_llm_started_ns
                                .get_or_insert(event.time_unix_nano);
                        }
                        state.subagent_call_scopes.insert(call_id, enclosing);
                        true
                    } else {
                        false
                    }
                }
                mfn_llm::FIRST_OUTPUT_EVENT => state.subagent_call_scopes.contains_key(&call_id),
                mfn_llm::REQUEST_FINISHED_EVENT => {
                    if let Some(enclosing) = state.subagent_call_scopes.get(&call_id).cloned() {
                        if let Some(binding) = state.bindings.get_mut(&enclosing) {
                            binding.last_llm_finished_ns = Some(
                                binding
                                    .last_llm_finished_ns
                                    .map_or(event.time_unix_nano, |prev| {
                                        prev.max(event.time_unix_nano)
                                    }),
                            );
                        }
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        self.deliver(emitted);
        is_subagent
    }

    /// Closes any promoted runs that did not emit a terminal finish event before turn exit.
    pub fn finish_open_runs(&self, status: &str, error: Option<&str>) {
        let mut emitted = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .expect("sub-agent observer state was not poisoned");
            let mut open_scopes: Vec<Vec<LoopPathEntry>> = state
                .bindings
                .values()
                .filter(|b| b.promoted && !b.finished)
                .map(|b| b.scope.clone())
                .collect();
            // Deepest children finish before their parent runs.
            open_scopes.sort_by_key(|scope| std::cmp::Reverse(scope.len()));
            for scope in open_scopes {
                finish_binding(
                    &mut state.bindings,
                    &scope,
                    status,
                    error.map(ToOwned::to_owned),
                    &mut emitted,
                );
            }
        }
        self.deliver(emitted);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn deepest_enclosing_scope(
    bindings: &BTreeMap<Vec<LoopPathEntry>, ToolBinding>,
    scope: &[LoopPathEntry],
) -> Option<Vec<LoopPathEntry>> {
    bindings
        .keys()
        .filter(|candidate| {
            !candidate.is_empty() && scope.len() > candidate.len() && scope.starts_with(candidate)
        })
        .max_by_key(|candidate| candidate.len())
        .cloned()
}

fn deepest_enclosing_scope_for_usage(
    bindings: &BTreeMap<Vec<LoopPathEntry>, ToolBinding>,
    usage_path: &[mfn_llm::UsageScope],
) -> Option<Vec<LoopPathEntry>> {
    bindings
        .keys()
        .filter(|candidate| {
            !candidate.is_empty()
                && usage_path.len() > candidate.len()
                && candidate
                    .iter()
                    .zip(usage_path.iter())
                    .all(|(entry, u)| entry.node_id() == u.node && entry.index().get() == u.index)
        })
        .max_by_key(|candidate| candidate.len())
        .cloned()
}

fn extract_tool_binding(inputs: &ValueRef) -> Option<(String, String, Option<String>, bool)> {
    if let Some(call) = inputs.get("call").and_then(ValueRef::as_object)
        && call.len() == 3
        && call.contains_key("arguments")
        && let (Some(tool_call_id), Some(name)) = (
            call.get("id")
                .and_then(ValueRef::as_str)
                .filter(|s| !s.trim().is_empty()),
            call.get("name")
                .and_then(ValueRef::as_str)
                .filter(|s| !s.trim().is_empty()),
        )
    {
        let explicit_model_call_id = inputs
            .get("model_call_id")
            .and_then(ValueRef::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned);
        let is_review = inputs.get("review_tools").is_some();
        return Some((
            tool_call_id.to_owned(),
            name.to_owned(),
            explicit_model_call_id,
            is_review,
        ));
    }

    if inputs.get("route").is_some()
        && let Some(ctx) = inputs.get("stream_context").and_then(ValueRef::as_object)
        && let (Some(tool_call_id), Some(name)) = (
            ctx.get("tool_call_id")
                .and_then(ValueRef::as_str)
                .filter(|s| !s.trim().is_empty()),
            ctx.get("name")
                .and_then(ValueRef::as_str)
                .filter(|s| !s.trim().is_empty()),
        )
    {
        let explicit_model_call_id = ctx
            .get("model_call_id")
            .and_then(ValueRef::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned);
        return Some((
            tool_call_id.to_owned(),
            name.to_owned(),
            explicit_model_call_id,
            false,
        ));
    }

    None
}

fn observe_tool_binding(state: &mut ObserverState, scope: &[LoopPathEntry], inputs: &ValueRef) {
    let Some((tool_call_id, raw_name, explicit_model_call_id, is_review)) =
        extract_tool_binding(inputs)
    else {
        return;
    };
    // Keep pre-execution auto-review runs distinct from the dispatched tool/sub-agent run
    // sharing the same `tool_call_id`, so approving a reviewed sub-agent never collides on
    // `call_path_key` in live previews or SQLite storage.
    let name = if is_review {
        format!("{raw_name} (review)")
    } else {
        raw_name
    };

    let key = scope.to_vec();
    if let Some(existing) = state.bindings.get_mut(&key) {
        if !existing.promoted
            && existing.frame.model_call_id == "turn"
            && let Some(model_call_id) = explicit_model_call_id
        {
            existing.frame.model_call_id = model_call_id.clone();
            if let Some(last) = existing.call_path.last_mut() {
                last.model_call_id = model_call_id;
            }
        }
        return;
    }

    let parent_scope = deepest_enclosing_scope(&state.bindings, scope);
    let model_call_id = explicit_model_call_id
        .or_else(|| {
            parent_scope
                .as_ref()
                .and_then(|ps| state.bindings.get(ps))
                .and_then(|parent| parent.last_llm_call_id.clone())
        })
        .unwrap_or_else(|| "turn".to_owned());

    let frame = AgentCallFrame {
        model_call_id,
        tool_call_id,
        name,
    };
    let mut call_path = parent_scope
        .as_ref()
        .and_then(|ps| state.bindings.get(ps))
        .map(|parent| parent.call_path.clone())
        .unwrap_or_default();
    call_path.push(frame.clone());

    state.bindings.insert(
        key.clone(),
        ToolBinding {
            scope: key,
            parent_scope,
            frame,
            call_path,
            started_at_ms: now_ms(),
            started_instant: Instant::now(),
            first_llm_started_ns: None,
            last_llm_finished_ns: None,
            model: None,
            promoted: false,
            finished: false,
            last_llm_call_id: None,
            last_error: None,
            emitted_tool_results: BTreeSet::new(),
        },
    );
}

fn promote_binding(
    bindings: &mut BTreeMap<Vec<LoopPathEntry>, ToolBinding>,
    scope: &[LoopPathEntry],
    model_hint: Option<String>,
    started_at_hint: Option<i64>,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    let parent_scope = bindings.get(scope).and_then(|b| b.parent_scope.clone());
    if let Some(parent_scope) = parent_scope {
        promote_binding(bindings, &parent_scope, None, None, emitted);
    }
    let Some(binding) = bindings.get_mut(scope) else {
        return;
    };
    if binding.promoted {
        if binding.model.is_none() && model_hint.is_some() {
            binding.model = model_hint;
        }
        return;
    }
    binding.promoted = true;
    if binding.model.is_none() {
        binding.model = model_hint;
    }
    emitted.push(SubAgentEventEnvelope {
        call_path: binding.call_path.clone(),
        event: SubAgentEvent::RunStarted {
            data: SubAgentRunStarted {
                agent_name: binding.frame.name.clone(),
                model: binding.model.clone(),
                started_at: started_at_hint.or(Some(binding.started_at_ms)),
            },
        },
    });
}

fn finish_binding(
    bindings: &mut BTreeMap<Vec<LoopPathEntry>, ToolBinding>,
    scope: &[LoopPathEntry],
    status: &str,
    error: Option<String>,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    let mut open_descendants: Vec<Vec<LoopPathEntry>> = bindings
        .values()
        .filter(|b| {
            b.promoted && !b.finished && b.scope.len() > scope.len() && b.scope.starts_with(scope)
        })
        .map(|b| b.scope.clone())
        .collect();
    open_descendants.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for child in open_descendants {
        finish_binding(bindings, &child, status, error.clone(), emitted);
    }

    let Some(binding) = bindings.get_mut(scope) else {
        return;
    };
    if !binding.promoted || binding.finished {
        return;
    }
    binding.finished = true;
    let duration_ms = binding
        .first_llm_started_ns
        .zip(binding.last_llm_finished_ns)
        .and_then(|(start, end)| end.checked_sub(start))
        .and_then(|delta| i64::try_from(delta / 1_000_000).ok())
        .or_else(|| i64::try_from(binding.started_instant.elapsed().as_millis()).ok());
    let final_error = if status == "succeeded" {
        None
    } else {
        error.or_else(|| binding.last_error.clone())
    };
    emitted.push(SubAgentEventEnvelope {
        call_path: binding.call_path.clone(),
        event: SubAgentEvent::RunFinished {
            data: SubAgentRunFinished {
                status: status.to_owned(),
                error: final_error,
                finished_at: Some(now_ms()),
                duration_ms,
            },
        },
    });
}

fn decode_value<T: serde::de::DeserializeOwned>(value: &ValueRef) -> Option<T> {
    serde_json::from_value(serde_json::to_value(value).ok()?).ok()
}

fn observe_emitted_snapshot(
    state: &mut ObserverState,
    scope: &[LoopPathEntry],
    outputs: &ValueRef,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    let Some(enclosing) = deepest_enclosing_scope(&state.bindings, scope) else {
        return;
    };

    // Nested `builtin.llm` text delta.
    if let Some(delta_val) = outputs.get("delta")
        && let Some(delta) = decode_value::<TextDelta>(delta_val)
        && !delta.text.is_empty()
        && !delta.model_call_id.trim().is_empty()
    {
        let call_id = delta.model_call_id.clone();
        promote_binding(&mut state.bindings, &enclosing, None, None, emitted);
        if let Some(binding) = state.bindings.get_mut(&enclosing) {
            binding.last_llm_call_id = Some(call_id);
            emitted.push(SubAgentEventEnvelope {
                call_path: binding.call_path.clone(),
                event: SubAgentEvent::Text { delta },
            });
        }
        return;
    }

    // Nested `builtin.llm` tool call argument delta.
    if let Some(tc_val) = outputs.get("tool_call_delta")
        && let Some(delta) = decode_value::<ToolCallDelta>(tc_val)
        && !delta.model_call_id.trim().is_empty()
    {
        let call_id = delta.model_call_id.clone();
        promote_binding(&mut state.bindings, &enclosing, None, None, emitted);
        if let Some(binding) = state.bindings.get_mut(&enclosing) {
            binding.last_llm_call_id = Some(call_id);
            emitted.push(SubAgentEventEnvelope {
                call_path: binding.call_path.clone(),
                event: SubAgentEvent::ToolCall { delta },
            });
        }
        return;
    }

    // Leaf tool `progress` string inside a promoted sub-agent.
    if let Some(progress) = outputs.get("progress").and_then(ValueRef::as_str)
        && !progress.is_empty()
        && let Some(leaf) = state.bindings.get(&enclosing)
        && let Some(parent_scope) = &leaf.parent_scope
        && let Some(parent) = state.bindings.get(parent_scope)
        && parent.promoted
    {
        let bounded = truncate_bytes(progress, MAX_TOOL_OUTPUT_BYTES);
        emitted.push(SubAgentEventEnvelope {
            call_path: parent.call_path.clone(),
            event: SubAgentEvent::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ToolOutputContext {
                        model_call_id: leaf.frame.model_call_id.clone(),
                        tool_call_id: leaf.frame.tool_call_id.clone(),
                        name: leaf.frame.name.clone(),
                    },
                    value: bounded.to_owned(),
                },
            },
        });
    }
}

fn observe_llm_completion(
    state: &mut ObserverState,
    scope: &[LoopPathEntry],
    outputs: &ValueRef,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    if outputs.get("outcome").is_none() {
        return;
    }
    let Some(usages_val) = outputs.get("usages") else {
        return;
    };
    let Some(mut usages) = decode_value::<Vec<CallUsage>>(usages_val) else {
        return;
    };
    if usages.len() != 1 {
        return;
    }
    let Some(enclosing) = deepest_enclosing_scope(&state.bindings, scope) else {
        return;
    };
    let mut usage = usages.remove(0);
    if usage.call_id.trim().is_empty() || !state.seen_llm_completions.insert(usage.call_id.clone())
    {
        return;
    }
    if usage.timing.is_none() {
        state.call_events.apply(std::slice::from_mut(&mut usage));
    }

    let is_compaction = usage
        .attribution
        .as_ref()
        .and_then(|a| a.purpose.as_deref())
        == Some("compaction");

    promote_binding(
        &mut state.bindings,
        &enclosing,
        Some(usage.model.clone()),
        usage.started_at,
        emitted,
    );
    let Some(binding) = state.bindings.get_mut(&enclosing) else {
        return;
    };
    if !is_compaction {
        binding.last_llm_call_id = Some(usage.call_id.clone());
        if outputs.get("status").and_then(ValueRef::as_str) == Some("failed")
            && let Some(err) = outputs.get("error").and_then(ValueRef::as_str)
            && !err.trim().is_empty()
        {
            binding.last_error = Some(err.to_owned());
        }
    }
    let call_path = binding.call_path.clone();

    if !is_compaction
        && let Some(messages_val) = outputs.get("messages")
        && let Some(messages) = decode_value::<Vec<ChatMessage>>(messages_val)
    {
        for message in messages {
            emitted.push(SubAgentEventEnvelope {
                call_path: call_path.clone(),
                event: SubAgentEvent::Message {
                    data: SubAgentMessageCommitted { message },
                },
            });
        }
    }

    emitted.push(SubAgentEventEnvelope {
        call_path,
        event: SubAgentEvent::Usage {
            data: SubAgentUsageRecorded { usage },
        },
    });
}

fn observe_router_completion(
    state: &mut ObserverState,
    scope: &[LoopPathEntry],
    inputs: &ValueRef,
    outputs: &ValueRef,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    if inputs.get("route").is_none() || inputs.get("arguments").is_none() {
        return;
    }
    let Some(result) = outputs.get("result") else {
        return;
    };
    let Some(binding) = state.bindings.get(scope) else {
        return;
    };
    if !binding.promoted || binding.finished {
        return;
    }
    let (status, error) = router_result_outcome(result);
    finish_binding(&mut state.bindings, scope, status, error, emitted);
}

fn router_result_outcome(result: &ValueRef) -> (&'static str, Option<String>) {
    if let Some(err) = result.get("error").and_then(ValueRef::as_str)
        && !err.trim().is_empty()
    {
        return ("failed", Some(err.to_owned()));
    }
    if let Some(inner) = result.get("outputs")
        && inner.get("status").and_then(ValueRef::as_str) == Some("failed")
    {
        let err = inner
            .get("error")
            .and_then(ValueRef::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned);
        return ("failed", err);
    }
    ("succeeded", None)
}

fn observe_review_approval_completion(
    state: &mut ObserverState,
    scope: &[LoopPathEntry],
    outputs: &ValueRef,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    let Some(entry) = outputs.get("entry").and_then(ValueRef::as_object) else {
        return;
    };
    if entry.get("approved").and_then(ValueRef::as_bool) != Some(true) {
        return;
    }
    let Some(tool_call_id) = entry
        .get("call")
        .and_then(|c| c.get("id"))
        .and_then(ValueRef::as_str)
    else {
        return;
    };
    if let Some(binding) = state.bindings.get(scope)
        && binding.frame.tool_call_id == tool_call_id
        && binding.promoted
        && !binding.finished
    {
        finish_binding(&mut state.bindings, scope, "succeeded", None, emitted);
    }
}

fn observe_tool_result_completion(
    state: &mut ObserverState,
    scope: &[LoopPathEntry],
    inputs: &ValueRef,
    outputs: &ValueRef,
    emitted: &mut Vec<SubAgentEventEnvelope>,
) {
    let Some(raw_result) = outputs.get("result") else {
        return;
    };
    let (tool_call_id, content) = if let Some(result) = raw_result.as_object() {
        if result.len() != 2 {
            return;
        }
        let (Some(tool_call_id), Some(content)) = (
            result
                .get("tool_call_id")
                .and_then(ValueRef::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned),
            result
                .get("content")
                .and_then(ValueRef::as_str)
                .map(ToOwned::to_owned),
        ) else {
            return;
        };
        (tool_call_id, content)
    } else if raw_result.as_str() == Some("[REDACTED]")
        && let Some(id) = inputs
            .get("call")
            .and_then(|c| c.get("id"))
            .and_then(ValueRef::as_str)
            .filter(|s| !s.trim().is_empty())
    {
        (id.to_owned(), "[REDACTED]".to_owned())
    } else {
        return;
    };

    let Some((promoted, finished, parent_scope)) = state.bindings.get(scope).and_then(|b| {
        (b.frame.tool_call_id == tool_call_id)
            .then(|| (b.promoted, b.finished, b.parent_scope.clone()))
    }) else {
        return;
    };

    if promoted && !finished {
        finish_binding(&mut state.bindings, scope, "succeeded", None, emitted);
    }

    if let Some(parent_scope) = parent_scope
        && let Some(parent) = state.bindings.get_mut(&parent_scope)
        && parent.promoted
        && parent.emitted_tool_results.insert(tool_call_id.clone())
    {
        emitted.push(SubAgentEventEnvelope {
            call_path: parent.call_path.clone(),
            event: SubAgentEvent::Message {
                data: SubAgentMessageCommitted {
                    message: ChatMessage::ToolResult {
                        tool_call_id,
                        content,
                        metadata: None,
                    },
                },
            },
        });
    }
}

fn truncate_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subagent::call_path_key;
    use serde_json::json;

    #[test]
    fn review_scope_uses_distinct_call_path_from_dispatched_subagent_scope() {
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&emitted);
        let observer = SubAgentObserver::new(move |env| sink.lock().unwrap().push(env));

        let review_scope = vec![
            LoopPathEntry::Call {
                call_id: "review_batch".into(),
            },
            LoopPathEntry::Loop {
                loop_id: "review_batch".into(),
                index: 0.try_into().unwrap(),
            },
        ];
        let dispatch_scope = vec![
            LoopPathEntry::Call {
                call_id: "dispatch".into(),
            },
            LoopPathEntry::Loop {
                loop_id: "dispatch".into(),
                index: 0.try_into().unwrap(),
            },
        ];

        // 1. Bind & promote review scope, then approve it.
        observer.observe_snapshot(
            &review_scope,
            &NodeSnapshot {
                inputs: ValueRef::from(json!({
                    "model_call_id": "m1",
                    "call": {"id": "call-sub", "name": "researcher", "arguments": {}},
                    "review_tools": ["researcher"]
                })),
                outputs: ValueRef::from(json!({})),
                skipped: Arc::default(),
                outcome: SnapshotOutcome::Started,
                error: None,
            },
        );
        let mut review_llm_scope = review_scope.clone();
        review_llm_scope.push(LoopPathEntry::Call {
            call_id: "review_call".into(),
        });
        observer.observe_snapshot(
            &review_llm_scope,
            &NodeSnapshot {
                inputs: ValueRef::from(json!({})),
                outputs: ValueRef::from(json!({
                    "delta": {"model_call_id": "rev-m1", "text": "checking"}
                })),
                skipped: Arc::default(),
                outcome: SnapshotOutcome::Emitted,
                error: None,
            },
        );
        observer.observe_snapshot(
            &review_scope,
            &NodeSnapshot {
                inputs: ValueRef::from(json!({
                    "call": {"id": "call-sub", "name": "researcher", "arguments": {}}
                })),
                outputs: ValueRef::from(json!({
                    "entry": {
                        "approved": true,
                        "call": {"id": "call-sub", "name": "researcher", "arguments": {}},
                        "denied": {}
                    }
                })),
                skipped: Arc::default(),
                outcome: SnapshotOutcome::Succeeded,
                error: None,
            },
        );

        // 2. Bind & promote the real dispatched sub-agent sharing `call-sub`.
        observer.observe_snapshot(
            &dispatch_scope,
            &NodeSnapshot {
                inputs: ValueRef::from(json!({
                    "model_call_id": "m1",
                    "call": {"id": "call-sub", "name": "researcher", "arguments": {}}
                })),
                outputs: ValueRef::from(json!({})),
                skipped: Arc::default(),
                outcome: SnapshotOutcome::Started,
                error: None,
            },
        );
        let mut dispatch_llm_scope = dispatch_scope.clone();
        dispatch_llm_scope.push(LoopPathEntry::Call {
            call_id: "execute".into(),
        });
        observer.observe_snapshot(
            &dispatch_llm_scope,
            &NodeSnapshot {
                inputs: ValueRef::from(json!({})),
                outputs: ValueRef::from(json!({
                    "delta": {"model_call_id": "sub-m1", "text": "investigating"}
                })),
                skipped: Arc::default(),
                outcome: SnapshotOutcome::Emitted,
                error: None,
            },
        );

        let events = emitted.lock().unwrap();
        let started: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                SubAgentEvent::RunStarted { data } => Some((
                    data.agent_name.clone(),
                    call_path_key(&e.call_path).unwrap(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 2, "events={events:?}");
        assert_eq!(started[0].0, "researcher (review)");
        assert_eq!(started[1].0, "researcher");
        assert_ne!(
            started[0].1, started[1].1,
            "review and dispatched sub-agent runs must not collide on call_path_key"
        );
    }
}
