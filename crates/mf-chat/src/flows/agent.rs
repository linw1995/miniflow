//! Chat-owned Agent and tool Flows. Tools are native input values, not graph templates.

use mf_runtime::{DefinitionParseError, WorkflowDefinition};

/// Project a native tool map into model-facing definitions.
/// The single catalog Iteration runs once before the Agent's model loop.
pub fn tool_catalog_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(env!("OUT_DIR"), "/tool-catalog.json")))
}

/// Validate and execute a batch against the same native callable map.
pub fn tool_uses_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(env!("OUT_DIR"), "/tool-uses.json")))
}

/// Join two message batches, forwarding the prefix unchanged when the suffix is empty.
fn agent_request_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/agent-request.json"
    )))
}

/// Validate and resolve optional `auto_review` configuration and custom `review_flow` portal state.
fn agent_review_config_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/agent-review-config.json"
    )))
}

/// Review a tool-call batch with either a custom `review_flow` portal or `mf-chat.tool-auto-review`.
fn agent_review_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(env!("OUT_DIR"), "/agent-review.json")))
}

/// Make one provider request with the shared chat/streaming contract.
pub fn agent_turn_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(env!("OUT_DIR"), "/agent-turn.json")))
}

/// Continue model requests with the fixed `params.tools` map while replies request tools.
/// Adding or replacing tools never changes this definition, its ports, or its body.
pub fn agent_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(env!("OUT_DIR"), "/agent.json")))
}

/// Validate ordinary and terminal tool declarations and project combined model definitions.
pub fn terminal_tool_catalog_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/terminal-tool-catalog.json"
    )))
}

/// Dispatch one tool-call batch, validating or executing a single terminal tool call.
pub fn terminal_tool_dispatch_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/terminal-tool-dispatch.json"
    )))
}

/// Run an agentic loop that terminates only when one of the declared terminal tools succeeds.
pub fn terminal_agent_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/terminal-agent.json"
    )))
}

/// Evaluate a pending tool call against trusted user intent and security policy (fail-closed).
///
/// Reuses the structured `loop.run` configuration from `terminal-agent.json` directly (without an
/// extra wrapper scope) with `callback:steering` removed so calling `mf-chat.tool-auto-review`
/// inside an interactive Agent never disables the outer Agent's steering callback and stays well
/// within `MAX_SCOPE_DEPTH` even for deeply nested sub-agents.
pub fn tool_auto_review_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    let mut review: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/tool-auto-review.json"
    )))
    .expect("embedded tool-auto-review.json is valid JSON");
    let mut terminal_agent: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/terminal-agent.json"
    )))
    .expect("embedded terminal-agent.json is valid JSON");

    let repeat = terminal_agent["nodes"]
        .as_array_mut()
        .expect("terminal-agent nodes array")
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("repeat"))
        .expect("terminal-agent repeat node");
    let mut repeat_config = repeat["config"].take();
    repeat_config
        .as_object_mut()
        .expect("terminal-agent repeat config")
        .remove("stream_outputs");
    // Auto-review bounds its own transcript via `max_transcript_messages`/`max_message_chars` and
    // must never invoke the outer host's compaction pipeline (which also halves compiled graph size
    // and instantiation time for every `mf-chat.agent` caller).
    repeat_config["body"]["flows"]
        .as_object_mut()
        .expect("terminal-agent repeat body flows")
        .remove("compact");
    let repeat_body_nodes = repeat_config["body"]["nodes"]
        .as_array_mut()
        .expect("terminal-agent repeat body nodes");
    repeat_body_nodes.retain(|node| {
        !matches!(
            node["id"].as_str(),
            Some("compaction_policy" | "effective_compaction")
        )
    });
    let compact = repeat_body_nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("compact"))
        .expect("terminal-agent compact node");
    *compact = serde_json::json!({
        "id": "compact",
        "kind": "builtin.code",
        "config": {
            "language": "cel",
            "inputs": {
                "messages": {"list": "object"},
                "append_messages": {"list": "object"}
            },
            "code": {
                "messages": "messages + append_messages",
                "compacted": "false",
                "blocking_error": "''",
                "usages": "[]"
            }
        },
        "inputs": {
            "messages": {"$ref": "%loop.working_messages"},
            "append_messages": {"$ref": "tool_exchange.messages"}
        }
    });
    let steering = repeat_body_nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("steering"))
        .expect("terminal-agent steering node");
    *steering = serde_json::json!({
        "id": "steering",
        "kind": "builtin.code",
        "config": {
            "language": "cel",
            "inputs": {},
            "code": {
                "messages": "[]"
            }
        }
    });
    // Retry transient reviewer provider failures (5xx, 429, timeout, transport/stream errors) up
    // to `max_retries` while failing fast on auth/client errors (400/401/403/404).
    let without_tools = repeat_body_nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("without_tools"))
        .expect("terminal-agent without_tools node");
    without_tools["config"]["inputs"]
        .as_object_mut()
        .expect("without_tools config inputs")
        .insert("turn_usages".into(), serde_json::json!({"list": "object"}));
    without_tools["inputs"]
        .as_object_mut()
        .expect("without_tools inputs")
        .insert(
            "turn_usages".into(),
            serde_json::json!({"$ref": "turn.usages"}),
        );
    let transient_expr = "cel.bind(err, size(turn_usages) > 0 && 'error' in turn_usages[0] && type(turn_usages[0].error) == string ? string(turn_usages[0].error) : '', turn_outcome == 'failed' && retries < max_retries && (max_iterations == 0u || iterations < max_iterations) && (err.contains('HTTP 408') || err.contains('HTTP 429') || err.contains('HTTP 500') || err.contains('HTTP 502') || err.contains('HTTP 503') || err.contains('HTTP 504') || err.contains('HTTP 520') || err.contains('HTTP 522') || err.contains('HTTP 524') || err.contains('HTTP 529') || err.contains('(timeout)') || err.contains('(transport)') || err.contains('(stream)')))";
    let wt_code = without_tools["config"]["code"]
        .as_object_mut()
        .expect("without_tools code");
    wt_code.insert(
        "next_retries".into(),
        serde_json::json!(format!(
            "cel.bind(retry_transient, {transient_expr}, turn_outcome == 'completed' || retry_transient ? retries + 1u : retries)"
        )),
    );
    wt_code.insert(
        "outcome".into(),
        serde_json::json!(format!(
            "cel.bind(retry_transient, {transient_expr}, retry_transient ? 'continue' : (turn_outcome != 'completed' ? turn_outcome : (retries + 1u) > max_retries ? 'max_retries' : max_iterations > 0u && iterations >= max_iterations ? 'max_iterations' : 'continue'))"
        )),
    );
    wt_code.insert(
        "messages".into(),
        serde_json::json!(format!(
            "cel.bind(retry_transient, {transient_expr}, retry_transient ? [] : (turn_outcome == 'completed' && (retries + 1u) <= max_retries && (max_iterations == 0u || iterations < max_iterations) ? turn_messages + [dyn({{'role': 'user', 'content': reminder_text}})] : turn_messages))"
        )),
    );
    wt_code.insert(
        "exchange".into(),
        serde_json::json!(format!(
            "cel.bind(retry_transient, {transient_expr}, retry_transient ? [] : turn_messages)"
        )),
    );
    wt_code.insert(
        "error".into(),
        serde_json::json!(format!(
            "cel.bind(retry_transient, {transient_expr}, retry_transient ? '' : (turn_outcome != 'completed' ? '' : (retries + 1u) > max_retries ? 'Terminal tool retries exhausted (' + string(max_retries) + '): model replied with plain text without calling a terminal tool.' : max_iterations > 0u && iterations >= max_iterations ? 'Reached maximum iterations (' + string(max_iterations) + ') without calling a terminal tool.' : ''))"
        )),
    );
    repeat_config["body"]["edges"]
        .as_array_mut()
        .expect("terminal-agent repeat body edges")
        .retain(|edge| edge["to_node"].as_str() != Some("compaction_policy"));
    if let Some(clusters) = repeat_config["body"]["clusters"].as_array_mut() {
        for cluster in clusters {
            if let Some(nodes) = cluster["nodes"].as_array_mut() {
                let had_compaction = nodes
                    .iter()
                    .any(|n| n.as_str() == Some("compaction_policy"));
                nodes.retain(|n| {
                    !matches!(
                        n.as_str(),
                        Some("compaction_policy" | "effective_compaction")
                    )
                });
                if had_compaction {
                    nodes.push(serde_json::json!("compact"));
                }
            }
        }
    }

    let review_loop = review["nodes"]
        .as_array_mut()
        .expect("tool-auto-review nodes array")
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("review"))
        .expect("tool-auto-review review node");
    review_loop["config"] = repeat_config;

    WorkflowDefinition::from_json(&review.to_string())
}

mf_runtime::register_builtin_flow!("tool-catalog", tool_catalog_definition);
mf_runtime::register_builtin_flow!("tool-uses", tool_uses_definition);
mf_runtime::register_builtin_flow!("agent-request", agent_request_definition);
mf_runtime::register_builtin_flow!("agent-review-config", agent_review_config_definition);
mf_runtime::register_builtin_flow!("agent-review", agent_review_definition);
mf_runtime::register_builtin_flow!("agent-turn", agent_turn_definition);
mf_runtime::register_builtin_flow!("agent", agent_definition);
mf_runtime::register_builtin_flow!("terminal-tool-catalog", terminal_tool_catalog_definition);
mf_runtime::register_builtin_flow!("terminal-tool-dispatch", terminal_tool_dispatch_definition);
mf_runtime::register_builtin_flow!("terminal-agent", terminal_agent_definition);
mf_runtime::register_builtin_flow!("tool-auto-review", tool_auto_review_definition);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn agent_is_one_fixed_definition_with_a_native_tool_collection_input() {
        let definition = agent_definition().unwrap();
        let params = definition
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "params")
            .unwrap();
        assert_eq!(
            params.config["parameters"]["tools"]["type"],
            json!({"map":"flow"})
        );
        assert_eq!(
            params.config["parameters"]["tool_properties"]["type"],
            json!({"map":"object"})
        );
        assert!(params.config["parameters"].get("descriptions").is_none());
        let repeat = definition
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "repeat")
            .unwrap();
        assert_eq!(repeat.kind, mf_runtime::LOOP_KIND);
        assert_eq!(
            repeat.config["until"],
            json!({"variable":"outcome","operator":"ne","value":"continue"})
        );
        assert!(repeat.config.get("max_iterations").is_none());
        let loop_inputs = repeat.config["inputs"].as_object().unwrap();
        assert!(!loop_inputs.contains_key("context"));
        assert_eq!(loop_inputs["tools"], json!({"map":"flow"}));
        assert_eq!(loop_inputs["tool_properties"], json!({"map":"object"}));
        let body: WorkflowDefinition =
            serde_json::from_value(repeat.config["body"].clone()).unwrap();
        assert_eq!(
            body.flows["compact"],
            serde_json::from_value(json!({"builtin":"mf-chat.chat-compact"})).unwrap()
        );
        let sites = body
            .nodes
            .iter()
            .filter_map(|node| node.config["flow"].as_str()?.strip_prefix("callback:"));
        assert_eq!(sites.collect::<Vec<_>>(), ["steering"]);
        let serialized = serde_json::to_string(&definition).unwrap();
        for synthetic in [
            "flow_0",
            "tool_0",
            "definition_0",
            "binding_0",
            "flow_inputs",
        ] {
            assert!(!serialized.contains(synthetic), "{synthetic}");
        }
        for alternative in ["append", "replace_context"] {
            assert!(
                definition
                    .outputs
                    .iter()
                    .any(|port| port.name == alternative && port.optional)
            );
        }
        assert!(
            definition
                .outputs
                .iter()
                .any(|output| output.name == "tool_output"
                    && output.node.as_str() == "repeat"
                    && output.port == "tool_output"
                    && output.optional)
        );
    }

    #[test]
    fn catalog_uses_one_projection_inside_a_native_iteration() {
        let definition = tool_catalog_definition().unwrap();
        let project = definition
            .nodes
            .iter()
            .find(|node| node.kind == mf_runtime::ITERATION_KIND)
            .unwrap();
        let body: WorkflowDefinition =
            serde_json::from_value(project.config["body"].clone()).unwrap();
        assert_eq!(
            body.nodes
                .iter()
                .filter(|node| node.kind == "builtin.code")
                .count(),
            1
        );
        assert!(
            body.nodes
                .iter()
                .all(|node| node.kind != "llm.tool_definition")
        );
        assert_eq!(
            definition
                .outputs
                .iter()
                .map(|output| output.name.as_ref())
                .collect::<Vec<_>>(),
            ["tools"]
        );
    }

    #[test]
    fn agent_turn_keeps_its_streaming_answer() {
        let turn = agent_turn_definition().unwrap();
        assert!(
            turn.outputs
                .iter()
                .any(|output| output.name == "answer" && output.port == "delta" && output.optional)
        );
    }

    #[test]
    fn terminal_agent_exposes_fixed_multi_terminal_contract() {
        let definition = terminal_agent_definition().unwrap();
        let params = definition
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "params")
            .unwrap();
        assert_eq!(
            params.config["parameters"]["terminal_tools"]["type"],
            json!({"map": "object"})
        );
        assert_eq!(
            params.config["parameters"]["tools"]["type"],
            json!({"map": "flow"})
        );
        assert_eq!(
            params.config["parameters"]["tool_properties"]["default"],
            json!({})
        );
        assert_eq!(
            params.config["parameters"]["max_iterations"]["default"],
            json!(0)
        );
        assert_eq!(
            params.config["parameters"]["max_retries"]["default"],
            json!(3)
        );
        for optional_output in [
            "terminal_tool",
            "payload",
            "tool_call",
            "append",
            "replace_context",
            "tool_output",
            "tool_call_delta",
            "answer",
        ] {
            assert!(
                definition
                    .outputs
                    .iter()
                    .any(|output| output.name == optional_output && output.optional),
                "missing optional output `{optional_output}`"
            );
        }
        assert!(terminal_tool_catalog_definition().is_ok());
        assert!(terminal_tool_dispatch_definition().is_ok());
    }

    #[test]
    fn tool_auto_review_exposes_fixed_guardian_contract() {
        let definition = tool_auto_review_definition().unwrap();
        let params = definition
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "params")
            .unwrap();
        assert_eq!(
            params.config["parameters"]["tool_name"]["type"],
            json!("string")
        );
        assert_eq!(
            params.config["parameters"]["arguments"]["type"],
            json!("object")
        );
        assert_eq!(
            params.config["parameters"]["tools"]["type"],
            json!({"map": "flow"})
        );
        assert!(
            params.config["parameters"]["tools"]
                .get("default")
                .is_none()
        );
        assert_eq!(
            params.config["parameters"]["deny_risk_levels"]["default"],
            json!(["high", "critical"])
        );
        for required_output in [
            "approved",
            "decision",
            "risk_level",
            "user_authorization",
            "rationale",
            "status",
            "usages",
        ] {
            assert!(
                definition
                    .outputs
                    .iter()
                    .any(|output| output.name == required_output && !output.optional),
                "missing required output `{required_output}`"
            );
        }
        assert!(
            definition
                .outputs
                .iter()
                .any(|output| output.name == "error" && output.optional)
        );
        assert!(agent_definition().is_ok());
    }
}
