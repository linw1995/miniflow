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
pub fn tool_auto_review_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/tool-auto-review.json"
    )))
}

/// Validate, optionally auto-review, and execute a tool-call batch against the native callable map.
pub fn reviewed_tool_uses_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!(concat!(
        env!("OUT_DIR"),
        "/reviewed-tool-uses.json"
    )))
}

/// Agent loop with opt-in pre-execution tool-call auto-review via `mf-chat.reviewed-tool-uses`.
///
/// Derived directly from `agent.json` and the `auto_review` config validator nodes in
/// `reviewed-tool-uses.json` so the Agent loop (turns, steering, compaction, continuation,
/// transcript publishing) and review config validation each have a single source of truth.
pub fn reviewed_agent_definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    let mut agent: serde_json::Value =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/agent.json")))
            .expect("embedded agent.json is valid JSON");
    let reviewed_tool_uses: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/reviewed-tool-uses.json"
    )))
    .expect("embedded reviewed-tool-uses.json is valid JSON");

    let extract_node = |id: &str| {
        reviewed_tool_uses["nodes"]
            .as_array()
            .expect("reviewed-tool-uses nodes array")
            .iter()
            .find(|node| node["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing node `{id}` in reviewed-tool-uses.json"))
            .clone()
    };
    let validate_review = extract_node("validate_review");
    let require_review_config = extract_node("require_review_config");
    let validated_auto_review = serde_json::json!({
        "id": "validated_auto_review",
        "kind": "builtin.identity",
        "inputs": {
            "input": {
                "$ref": "params.auto_review"
            }
        }
    });

    let nodes = agent["nodes"].as_array_mut().expect("agent nodes array");
    let params = nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("params"))
        .expect("agent params node");
    let parameters = params["config"]["parameters"]
        .as_object_mut()
        .expect("agent params.config.parameters");
    parameters.insert(
        "auto_review".into(),
        serde_json::json!({
            "type": "object",
            "default": { "enabled": false },
            "secret": false
        }),
    );
    parameters.insert(
        "review_api_key".into(),
        serde_json::json!({
            "type": "string",
            "default": ""
        }),
    );
    parameters.insert(
        "review_workspace_root".into(),
        serde_json::json!({
            "type": "string",
            "default": ""
        }),
    );

    let repeat = nodes
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("repeat"))
        .expect("agent repeat node");
    let loop_inputs = repeat["config"]["inputs"]
        .as_object_mut()
        .expect("repeat config.inputs");
    loop_inputs.insert("auto_review".into(), serde_json::json!("object"));
    loop_inputs.insert("review_api_key".into(), serde_json::json!("string"));
    loop_inputs.insert("review_workspace_root".into(), serde_json::json!("string"));

    let repeat_inputs = repeat["inputs"].as_object_mut().expect("repeat inputs");
    repeat_inputs.insert(
        "auto_review".into(),
        serde_json::json!({ "$ref": "validated_auto_review.value" }),
    );
    repeat_inputs.insert(
        "review_api_key".into(),
        serde_json::json!({ "$ref": "params.review_api_key" }),
    );
    repeat_inputs.insert(
        "review_workspace_root".into(),
        serde_json::json!({ "$ref": "params.review_workspace_root" }),
    );

    let body = &mut repeat["config"]["body"];
    let body_flows = body["flows"]
        .as_object_mut()
        .expect("repeat body flows map");
    body_flows.remove("tool-uses");
    body_flows.insert(
        "reviewed-tool-uses".into(),
        serde_json::json!({ "builtin": "mf-chat.reviewed-tool-uses" }),
    );
    let dispatch = body["nodes"]
        .as_array_mut()
        .expect("repeat body nodes")
        .iter_mut()
        .find(|node| node["id"].as_str() == Some("dispatch"))
        .expect("repeat body dispatch node");
    dispatch["config"]["flow"] = serde_json::json!("reviewed-tool-uses");
    let dispatch_inputs = dispatch["inputs"].as_object_mut().expect("dispatch inputs");
    dispatch_inputs.insert(
        "params.messages".into(),
        serde_json::json!({ "$ref": "reply.review_messages" }),
    );
    dispatch_inputs.insert(
        "params.auto_review".into(),
        serde_json::json!({ "$ref": "%loop.auto_review" }),
    );
    dispatch_inputs.insert(
        "params.review_api_key".into(),
        serde_json::json!({ "$ref": "%loop.review_api_key" }),
    );
    dispatch_inputs.insert(
        "params.workspace_root".into(),
        serde_json::json!({ "$ref": "%loop.review_workspace_root" }),
    );

    let repeat_pos = nodes
        .iter()
        .position(|node| node["id"].as_str() == Some("repeat"))
        .expect("repeat node index");
    nodes.splice(
        repeat_pos..repeat_pos,
        [
            validate_review,
            require_review_config,
            validated_auto_review,
        ],
    );

    let edges = agent["edges"].as_array_mut().expect("agent edges array");
    edges.splice(
        0..0,
        [
            serde_json::json!({
                "from_node": "validate_review",
                "to_node": "require_review_config"
            }),
            serde_json::json!({
                "from_node": "require_review_config",
                "to_node": "validated_auto_review"
            }),
        ],
    );

    let prepare = agent["clusters"]
        .as_array_mut()
        .expect("agent clusters array")
        .iter_mut()
        .find(|cluster| cluster["label"].as_str() == Some("Prepare agent"))
        .expect("Prepare agent cluster");
    prepare["annotation"] = serde_json::json!(
        "Read the request, validate optional auto-review configuration, and build the tool catalog once."
    );
    let prepare_nodes = prepare["nodes"]
        .as_array_mut()
        .expect("Prepare agent cluster nodes");
    prepare_nodes.extend([
        serde_json::json!("validate_review"),
        serde_json::json!("require_review_config"),
        serde_json::json!("validated_auto_review"),
    ]);

    WorkflowDefinition::from_json(&agent.to_string())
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
mf_runtime::register_builtin_flow!("reviewed-tool-uses", reviewed_tool_uses_definition);
mf_runtime::register_builtin_flow!("reviewed-agent", reviewed_agent_definition);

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
        assert!(reviewed_tool_uses_definition().is_ok());
        assert!(reviewed_agent_definition().is_ok());
    }
}
