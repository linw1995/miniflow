#![allow(dead_code)]
//! Caller-owned native tool values for integration tests, not production graph generators.

use mf_chat as _;
use mf_compiler::WorkflowDefinition;
use mfn_llm::tools::ParameterDescription;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct FlowTool {
    pub description: String,
    pub parameters: BTreeMap<String, ParameterDescription>,
    pub body: WorkflowDefinition,
}

fn edge(node: &str, port: &str) -> Value {
    json!({"$ref":format!("{node}.{port}")})
}

pub fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

pub fn local_dependencies() -> Value {
    let crates = crates_dir();
    json!({
        "chat":{"package":"mf-chat", "path":crates.join("mf-chat")},
        "core":{"package":"mfn-core", "path":crates.join("builtin-nodes/core")},
        "code":{"package":"mfn-code", "path":crates.join("builtin-nodes/code")},
        "llm":{"package":"mfn-llm", "path":crates.join("builtin-nodes/llm")}
    })
}

// Tool bodies may themselves contain inline Flows. Keep every source declaration
// consistent with the caller's local packages, including fixture example bodies.
pub fn select_local_sources(value: &mut Value, dependencies: &Value) {
    match value {
        Value::Object(fields) => {
            if fields.contains_key("version") && fields.contains_key("nodes") {
                fields.insert("dependencies".into(), dependencies.clone());
            }
            for value in fields.values_mut() {
                select_local_sources(value, dependencies);
            }
        }
        Value::Array(values) => {
            for value in values {
                select_local_sources(value, dependencies);
            }
        }
        _ => {}
    }
}

/// Assembles the two collections dispatch needs.
///
/// `tools` holds the native capabilities bound to router children; `tool_properties`
/// holds the plain JSON each body publishes about itself, joined with the
/// caller-owned description and parameter documentation. Flow values never enter
/// JSON or CEL.
fn caller(tools: BTreeMap<String, FlowTool>) -> Value {
    let dependencies = local_dependencies();
    let mut nodes = Vec::new();
    let mut flow_fields = BTreeMap::new();
    let mut flow_inputs = BTreeMap::new();
    let mut property_fields = BTreeMap::new();
    let mut property_inputs = BTreeMap::new();
    for (name, tool) in tools {
        let producer = format!("tool_{name}");
        let description = format!("{producer}_description");
        let parameters = format!("{producer}_parameters");
        let properties = format!("{producer}_properties");
        let mut body = serde_json::to_value(tool.body).unwrap();
        select_local_sources(&mut body, &dependencies);
        nodes.extend([
            json!({
                "id":producer,"kind":"builtin.constant", "config":{"type":"flow","value":body}
            }),
            json!({"id":description,"kind":"builtin.constant","config":{"value":tool.description}}),
            json!({"id":parameters,"kind":"builtin.constant","config":{"value":tool.parameters}}),
            json!({
                "id":properties,"kind":"builtin.object",
                "config":{"fields":{"description":"string","parameters":"object","interface":"object"}},
                "inputs":{
                    "description":edge(&description,"value"),
                    "parameters":edge(&parameters,"value"),
                    "interface":edge(&producer,"properties")
                }
            }),
        ]);
        flow_fields.insert(name.clone(), "flow");
        flow_inputs.insert(name.clone(), edge(&producer, "value"));
        property_fields.insert(name.clone(), "object");
        property_inputs.insert(name, edge(&properties, "value"));
    }
    // These nodes construct native maps; Flow values never enter JSON/CEL.
    nodes.push(json!({
        "id":"tools","kind":"builtin.object","config":{"fields":flow_fields},"inputs":flow_inputs
    }));
    nodes.push(json!({
        "id":"tool_properties","kind":"builtin.object",
        "config":{"fields":property_fields},"inputs":property_inputs
    }));
    json!({
        "version":"2026-10-28", "dependencies":dependencies,
        "nodes":nodes,"outputs":[]
    })
}

pub fn without_specialized_routes(graph: &mf_runtime::CompiledGraph) -> mf_runtime::CompiledGraph {
    let mut graph = graph.clone();
    graph.children.retain(|_, children| {
        !children
            .values()
            .all(|child| child.relations.static_binding)
    });
    for node in &mut graph.definition.nodes {
        if node.config.get("routes").is_some() {
            node.config["routes"] = json!([]);
            node.config.as_object_mut().unwrap().remove("enables");
        }
        if let Some(children) = graph.children.get_mut(&node.id) {
            for (binding, child) in children {
                *child = without_specialized_routes(child);
                node.set_node_flow(binding, child.definition.clone())
                    .unwrap();
            }
        }
    }
    graph
}

pub fn configured_tools(tools: BTreeMap<String, FlowTool>) -> WorkflowDefinition {
    let mut value = caller(tools);
    value["flows"] = json!({
        "tool-catalog":{"builtin":"mf-chat.tool-catalog"},
        "tool-uses":{"builtin":"mf-chat.tool-uses"}
    });
    value["nodes"].as_array_mut().unwrap().extend([
        json!({"id":"params","kind":"builtin.parameters","config":{"parameters":{
            "calls":{"type":{"list":"object"},"secret":false}
        }}}),
        json!({"id":"catalog","kind":"workflow.call","config":{"flow":"tool-catalog"},"inputs":{
            "params.properties":edge("tool_properties","value")
        }}),
        json!({"id":"dispatch","kind":"workflow.call","config":{"flow":"tool-uses"},"inputs":{
            "params.calls":edge("params","calls"),
            "params.tools":edge("tools","value"),
            "params.tool_properties":edge("tool_properties","value")
        }}),
    ]);
    // ToolUses reads the same native Flows directly. Its execution still waits
    // for the catalog's real projection/metadata validation to succeed.
    value["edges"] = json!([
        {"from_node":"catalog","from_output":"tools","to_node":"dispatch"}
    ]);
    value["outputs"] = json!([
        {"name":"catalog","node":"catalog","port":"tools"},
        {"name":"results","node":"dispatch","port":"results"}
    ]);
    WorkflowDefinition::from_json(&value.to_string()).unwrap()
}

pub fn configured_agent(tools: BTreeMap<String, FlowTool>) -> WorkflowDefinition {
    let mut value = caller(tools);
    value["flows"] = json!({"agent":{"builtin":"mf-chat.agent"}});
    let parameters = json!({
        "messages":{"type":{"list":"object"}},
        "context":{"type":"object","default":{"compaction":{"enabled":false}},"secret":false},
        "model":{"type":"string","default":"your-model","secret":false},
        "base_url":{"type":"string","default":"https://api.openai.com/v1","secret":false},
        "api_key":{"type":"string","env":"OPENAI_API_KEY"}
    });
    let mut inputs = serde_json::Map::new();
    for name in ["messages", "context", "model", "base_url", "api_key"] {
        inputs.insert(format!("params.{name}"), edge("params", name));
    }
    inputs.insert("params.tools".into(), edge("tools", "value"));
    inputs.insert(
        "params.tool_properties".into(),
        edge("tool_properties", "value"),
    );
    value["nodes"].as_array_mut().unwrap().extend([
        json!({"id":"params","kind":"builtin.parameters","config":{"parameters":parameters}}),
        json!({"id":"agent","kind":"workflow.call","config":{"flow":"agent"},"inputs":inputs}),
    ]);
    value["outputs"] = json!([
        {"name":"answer","node":"agent","port":"answer","optional":true},
        {"name":"status","node":"agent","port":"status"},
        {"name":"text","node":"agent","port":"text"},
        {"name":"messages","node":"agent","port":"messages"},
        {"name":"usages","node":"agent","port":"usages"},
        {"name":"error","node":"agent","port":"error","optional":true},
        {"name":"append","node":"agent","port":"append","optional":true},
        {"name":"replace_context","node":"agent","port":"replace_context","optional":true}
    ]);
    WorkflowDefinition::from_json(&value.to_string()).unwrap()
}
