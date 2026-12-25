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
/// Reuses the structured terminal-agent loop from `terminal-agent.json` with `callback:steering`
/// removed and explicit model/endpoint/api_key inputs required so calling `mf-chat.tool-auto-review`
/// inside an interactive Agent never disables the outer Agent's steering callback.
pub fn tool_auto_review_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    let mut review: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/tool-auto-review.json"
    )))
    .expect("embedded tool-auto-review.json is valid JSON");
    let mut core: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/terminal-agent.json"
    )))
    .expect("embedded terminal-agent.json is valid JSON");

    // Strip defaults/env fallbacks on reviewer credentials and disable host steering inside the
    // embedded terminal-agent loop so outer agent steering stays uniquely bound.
    let core_nodes = core["nodes"]
        .as_array_mut()
        .expect("terminal-agent nodes array");
    let core_params = core_nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("params"))
        .expect("terminal-agent params node");
    let parameters = core_params["config"]["parameters"]
        .as_object_mut()
        .expect("terminal-agent params.config.parameters");
    for name in ["model", "base_url"] {
        if let Some(param) = parameters
            .get_mut(name)
            .and_then(serde_json::Value::as_object_mut)
        {
            param.remove("default");
        }
    }
    if let Some(api_key) = parameters
        .get_mut("api_key")
        .and_then(serde_json::Value::as_object_mut)
    {
        api_key.remove("env");
        api_key.remove("default");
    }
    let repeat = core_nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("repeat"))
        .expect("terminal-agent repeat node");
    let repeat_body_nodes = repeat["config"]["body"]["nodes"]
        .as_array_mut()
        .expect("terminal-agent repeat body nodes");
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
    core.as_object_mut()
        .expect("terminal-agent root object")
        .remove("dependencies");

    let review_call = review["nodes"]
        .as_array_mut()
        .expect("tool-auto-review nodes array")
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("review"))
        .expect("tool-auto-review review node");
    review_call["config"]
        .as_object_mut()
        .expect("review node config")
        .insert("body".into(), core);

    WorkflowDefinition::from_json(&review.to_string())
}

mf_runtime::register_builtin_flow!("tool-catalog", tool_catalog_definition);
mf_runtime::register_builtin_flow!("tool-uses", tool_uses_definition);
mf_runtime::register_builtin_flow!("agent-request", agent_request_definition);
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
