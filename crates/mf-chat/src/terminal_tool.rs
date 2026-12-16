//! Nodes supporting JSON Schema validation and multi-terminal-tool agent catalogs.

use crate::json_schema::{self, JsonSchemaError};
use mf_runtime::{
    ExecutionContext, Inputs, NodeBuildError, NodeExecutionError, NodeFactory, NodeMetadata,
    NodePortContract, NodePorts, NodeRegistration, NodeResult, Outputs, PortSpec, PreparedNode,
    TaskNode, ValueRef, ValueType, deserialize_config,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::collections::BTreeMap;

pub const VALIDATE_JSON_SCHEMA_KIND: &str = "chat.validate_json_schema";
pub const PREPARE_TERMINAL_TOOLS_KIND: &str = "chat.prepare_terminal_tools";

#[derive(Debug, Snafu)]
pub enum TerminalToolError {
    #[snafu(transparent)]
    Schema { source: JsonSchemaError },
    #[snafu(display("could not encode node input `{input}` as JSON: {source}"))]
    EncodeInput {
        input: &'static str,
        source: serde_json::Error,
    },
    #[snafu(display("invalid terminal tool configuration: {message}"))]
    InvalidConfig { message: String },
}

impl From<TerminalToolError> for NodeExecutionError {
    fn from(source: TerminalToolError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyConfig {}

struct ValidateJsonSchemaNode;

impl NodePortContract for ValidateJsonSchemaNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: vec![
                PortSpec::new("schema", ValueType::Object, true),
                PortSpec::new("value", ValueType::Any, true),
            ],
            outputs: vec![
                PortSpec::new("valid", ValueType::Boolean, true),
                PortSpec::new("error", ValueType::String, true),
            ],
        }
    }
}

impl TaskNode for ValidateJsonSchemaNode {
    fn execute(
        &self,
        inputs: Inputs,
        _context: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let schema_ref = &inputs["schema"];
        let value_ref = &inputs["value"];
        let schema =
            serde_json::to_value(schema_ref).context(EncodeInputSnafu { input: "schema" })?;
        let value = serde_json::to_value(value_ref).context(EncodeInputSnafu { input: "value" })?;
        let errors =
            json_schema::validate_instance(&schema, &value).map_err(TerminalToolError::from)?;
        let valid = errors.is_empty();
        let error = ValueRef::from(json_schema::format_errors(&errors))
            .inherit_secrets([schema_ref, value_ref]);
        Ok(Outputs::from([("valid".into(), valid.into()), ("error".into(), error)]).into())
    }
}

struct PrepareTerminalToolsNode;

impl NodePortContract for PrepareTerminalToolsNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: vec![
                PortSpec::new(
                    "terminal_tools",
                    ValueType::Map(Box::new(ValueType::Object)),
                    true,
                ),
                PortSpec::new(
                    "tool_properties",
                    ValueType::Map(Box::new(ValueType::Object)),
                    true,
                ),
                PortSpec::new("tools", ValueType::Map(Box::new(ValueType::Flow)), true),
            ],
            outputs: vec![
                PortSpec::new("tools", ValueType::List(Box::new(ValueType::Object)), true),
                PortSpec::new(
                    "terminal_specs",
                    ValueType::Map(Box::new(ValueType::Object)),
                    true,
                ),
                PortSpec::new(
                    "terminal_names",
                    ValueType::List(Box::new(ValueType::String)),
                    true,
                ),
                PortSpec::new("default_reminder", ValueType::String, true),
            ],
        }
    }
}

impl TaskNode for PrepareTerminalToolsNode {
    fn execute(
        &self,
        inputs: Inputs,
        _context: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let terminal_ref = &inputs["terminal_tools"];
        let ordinary_ref = &inputs["tool_properties"];
        let flows_ref = &inputs["tools"];

        let flow_keys: Vec<String> = flows_ref
            .as_object()
            .context(InvalidConfigSnafu {
                message: "`tools` must be a map of flows",
            })?
            .keys()
            .map(|key| key.to_string())
            .collect();

        let terminal_val = serde_json::to_value(terminal_ref).context(EncodeInputSnafu {
            input: "terminal_tools",
        })?;
        let ordinary_val = serde_json::to_value(ordinary_ref).context(EncodeInputSnafu {
            input: "tool_properties",
        })?;

        let terminal_map = terminal_val.as_object().context(InvalidConfigSnafu {
            message: "`terminal_tools` must be a JSON object",
        })?;
        let ordinary_map = ordinary_val.as_object().context(InvalidConfigSnafu {
            message: "`tool_properties` must be a JSON object",
        })?;

        ensure!(
            !terminal_map.is_empty(),
            InvalidConfigSnafu {
                message: "`terminal_tools` must declare at least one terminal tool",
            }
        );

        let mut model_definitions: Vec<Value> = Vec::new();
        let mut terminal_specs: BTreeMap<String, Value> = BTreeMap::new();
        let mut terminal_names: Vec<Value> = Vec::new();

        // 1. Validate and project ordinary tools.
        for (name, prop) in ordinary_map {
            ensure!(
                valid_tool_name(name),
                InvalidConfigSnafu {
                    message: format!(
                        "ordinary tool `{name}` must have 1-64 ASCII letters, digits, underscores, or hyphens"
                    ),
                }
            );
            ensure!(
                !terminal_map.contains_key(name),
                InvalidConfigSnafu {
                    message: format!(
                        "tool `{name}` cannot be declared in both `tool_properties` and `terminal_tools`"
                    ),
                }
            );
            let item = prop.as_object().context(InvalidConfigSnafu {
                message: format!("ordinary tool `{name}` properties must be an object"),
            })?;
            let (definition, _schema, _plain) = project_flow_tool(name, item)?;
            model_definitions.push(definition);
        }

        // 2. Validate and project terminal tools (Schema mode and/or Flow mode).
        for (name, spec_val) in terminal_map {
            ensure!(
                valid_tool_name(name),
                InvalidConfigSnafu {
                    message: format!(
                        "terminal tool `{name}` must have 1-64 ASCII letters, digits, underscores, or hyphens"
                    ),
                }
            );
            let spec = spec_val.as_object().context(InvalidConfigSnafu {
                message: format!("terminal tool `{name}` declaration must be an object"),
            })?;
            for key in spec.keys() {
                ensure!(
                    matches!(
                        key.as_str(),
                        "description" | "input_schema" | "interface" | "parameters"
                    ),
                    InvalidConfigSnafu {
                        message: format!("terminal tool `{name}` contains unknown field `{key}`"),
                    }
                );
            }
            let description = spec
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .context(InvalidConfigSnafu {
                    message: format!("terminal tool `{name}` requires a nonblank `description`"),
                })?;

            let has_schema = spec.contains_key("input_schema");
            let has_interface = spec.contains_key("interface");
            ensure!(
                has_schema ^ has_interface,
                InvalidConfigSnafu {
                    message: format!(
                        "terminal tool `{name}` must specify exactly one of `input_schema` (schema mode) or `interface` (flow mode)"
                    ),
                }
            );

            let has_flow = flow_keys.iter().any(|key| key == name);
            if has_schema {
                ensure!(
                    !spec.contains_key("parameters"),
                    InvalidConfigSnafu {
                        message: format!(
                            "schema-mode terminal tool `{name}` cannot also declare `parameters`; put field documentation in `input_schema`"
                        ),
                    }
                );
                ensure!(
                    !has_flow,
                    InvalidConfigSnafu {
                        message: format!(
                            "schema-mode terminal tool `{name}` collides with a Flow entry in `tools`"
                        ),
                    }
                );
                let input_schema = &spec["input_schema"];
                ensure!(
                    input_schema.as_object().is_some()
                        && input_schema.get("type").and_then(Value::as_str) == Some("object"),
                    InvalidConfigSnafu {
                        message: format!(
                            "schema-mode terminal tool `{name}` requires `input_schema` to be a JSON Schema object with `type: \"object\"`"
                        ),
                    }
                );
                json_schema::validate_schema(input_schema).map_err(TerminalToolError::from)?;
                model_definitions.push(json!({
                    "name": name,
                    "description": description,
                    "input_schema": input_schema,
                }));
                terminal_specs.insert(
                    name.clone(),
                    json!({
                        "mode": "schema",
                        "input_schema": input_schema,
                        "plain": false,
                    }),
                );
            } else {
                ensure!(
                    has_flow,
                    InvalidConfigSnafu {
                        message: format!(
                            "flow-mode terminal tool `{name}` requires a matching Flow entry `{name}` in `tools`"
                        ),
                    }
                );
                let (definition, input_schema, plain) = project_flow_tool(name, spec)?;
                model_definitions.push(definition);
                terminal_specs.insert(
                    name.clone(),
                    json!({
                        "mode": "flow",
                        "input_schema": input_schema,
                        "interface": spec["interface"],
                        "plain": plain,
                    }),
                );
            }
            terminal_names.push(Value::String(name.clone()));
        }

        let names_list: Vec<&str> = terminal_names.iter().filter_map(Value::as_str).collect();
        let default_reminder = if names_list.len() == 1 {
            format!(
                "You must finish by calling the `{}` tool with valid JSON arguments matching its schema. Do not reply with plain text.",
                names_list[0]
            )
        } else {
            let formatted = names_list
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "You must finish by calling one of the terminal tools ({formatted}) with valid JSON arguments matching its schema. Do not reply with plain text."
            )
        };

        let tools_out = ValueRef::from(Value::Array(model_definitions))
            .inherit_secrets([terminal_ref, ordinary_ref]);
        let specs_out = ValueRef::from(Value::Object(
            terminal_specs.into_iter().collect::<Map<String, Value>>(),
        ))
        .inherit_secrets([terminal_ref, ordinary_ref]);
        let names_out =
            ValueRef::from(Value::Array(terminal_names)).inherit_secrets([terminal_ref]);
        let reminder_out = ValueRef::from(default_reminder).inherit_secrets([terminal_ref]);

        Ok(Outputs::from([
            ("tools".into(), tools_out),
            ("terminal_specs".into(), specs_out),
            ("terminal_names".into(), names_out),
            ("default_reminder".into(), reminder_out),
        ])
        .into())
    }
}

fn project_flow_tool(
    name: &str,
    item: &Map<String, Value>,
) -> Result<(Value, Value, bool), TerminalToolError> {
    let description =
        item.get("description")
            .and_then(Value::as_str)
            .context(InvalidConfigSnafu {
                message: format!("tool `{name}` requires a string `description`"),
            })?;
    let interface =
        item.get("interface")
            .and_then(Value::as_object)
            .context(InvalidConfigSnafu {
                message: format!("tool `{name}` requires an `interface` object"),
            })?;
    let callable = interface
        .get("callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let streams_ok = interface
        .get("streams")
        .and_then(Value::as_array)
        .is_some_and(|streams| {
            streams.iter().all(|stream| {
                stream.get("name").and_then(Value::as_str) == Some("progress")
                    && stream.get("type").and_then(Value::as_str) == Some("string")
            })
        });
    ensure!(
        callable && streams_ok,
        InvalidConfigSnafu {
            message: format!(
                "tool `{name}` requires exactly one startup node, a terminal interface, no stdin, and at most a string progress stream"
            ),
        }
    );

    let parameters = interface
        .get("parameters")
        .and_then(Value::as_array)
        .context(InvalidConfigSnafu {
            message: format!("tool `{name}` interface is missing `parameters`"),
        })?;

    let portable = parameters.iter().all(|param| {
        let secret = param
            .get("secret")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let configured = param
            .get("configured")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let runtime_only = param
            .get("runtime_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        secret || configured || !runtime_only
    });
    ensure!(
        portable,
        InvalidConfigSnafu {
            message: format!("tool `{name}` inputs cannot expose runtime-only values to a model"),
        }
    );

    let docs = match item.get("parameters") {
        None => None,
        Some(value) => Some(value.as_object().context(InvalidConfigSnafu {
            message: format!("tool `{name}` `parameters` documentation must be an object"),
        })?),
    };
    if let Some(docs) = docs {
        for (doc_key, doc_val) in docs {
            ensure!(
                doc_val.is_object(),
                InvalidConfigSnafu {
                    message: format!(
                        "tool `{name}` parameter documentation for `{doc_key}` must be an object"
                    ),
                }
            );
            let declared_public = parameters.iter().any(|param| {
                param.get("name").and_then(Value::as_str) == Some(doc_key.as_str())
                    && !param
                        .get("secret")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            });
            ensure!(
                declared_public,
                InvalidConfigSnafu {
                    message: format!(
                        "tool `{name}` documentation `{doc_key}` must describe a declared public input"
                    ),
                }
            );
        }
    }

    let allowed = interface
        .get("allowed")
        .and_then(Value::as_object)
        .context(InvalidConfigSnafu {
            message: format!("tool `{name}` interface is missing `allowed`"),
        })?;
    let required = interface
        .get("required")
        .and_then(Value::as_array)
        .context(InvalidConfigSnafu {
            message: format!("tool `{name}` interface is missing `required`"),
        })?;

    let mut properties = Map::new();
    for (param_name, base_schema) in allowed {
        let mut merged = base_schema
            .as_object()
            .cloned()
            .context(InvalidConfigSnafu {
                message: format!(
                    "tool `{name}` allowed schema for `{param_name}` must be an object"
                ),
            })?;
        if let Some(extra) = docs
            .and_then(|map| map.get(param_name))
            .and_then(Value::as_object)
        {
            for (k, v) in extra {
                merged.insert(k.clone(), v.clone());
            }
        }
        properties.insert(param_name.clone(), Value::Object(merged));
    }

    let input_schema = json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": required,
        "additionalProperties": false,
    });
    json_schema::validate_schema(&input_schema)?;

    let plain = interface
        .get("plain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let definition = json!({
        "name": name,
        "description": description,
        "input_schema": input_schema,
    });
    Ok((definition, input_schema, plain))
}

fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn validate_json_schema_factory(config: Value) -> Result<PreparedNode, NodeBuildError> {
    let _: EmptyConfig = deserialize_config(config)?;
    PreparedNode::new(ValidateJsonSchemaNode, NodeMetadata::default())
}

fn prepare_terminal_tools_factory(config: Value) -> Result<PreparedNode, NodeBuildError> {
    let _: EmptyConfig = deserialize_config(config)?;
    PreparedNode::new(PrepareTerminalToolsNode, NodeMetadata::default())
}

inventory::submit! {
    NodeRegistration {
        kind: VALIDATE_JSON_SCHEMA_KIND,
        factory: NodeFactory::Plain(validate_json_schema_factory),
    }
}

inventory::submit! {
    NodeRegistration {
        kind: PREPARE_TERMINAL_TOOLS_KIND,
        factory: NodeFactory::Plain(prepare_terminal_tools_factory),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{FlowValue, NodeRegistry, PreparedSubgraph};

    fn dummy_flow() -> ValueRef {
        FlowValue::new(PreparedSubgraph::new(Vec::new(), Vec::new(), |_| {
            Ok(Outputs::new())
        }))
        .unwrap()
        .into()
    }

    fn callable_interface() -> Value {
        json!({
            "callable": true,
            "startup": "params",
            "parameters": [{
                "name": "answer",
                "type": "string",
                "schema": {"type": "string"},
                "required": true,
                "secret": false,
                "has_env": false,
                "has_default": false,
                "runtime_only": false
            }],
            "allowed": {"answer": {"type": "string"}},
            "required": ["answer"],
            "plain": false,
            "outputs": [{"name": "answer", "type": "string", "schema": {"type": "string"}, "required": true}],
            "streams": [],
            "stdin": {}
        })
    }

    #[test]
    fn validate_json_schema_node_reports_errors_and_inherits_secrets() {
        let registry = NodeRegistry::from_inventory().unwrap();
        let node = registry
            .get(VALIDATE_JSON_SCHEMA_KIND)
            .unwrap()
            .instantiate(json!({}))
            .unwrap()
            .execution
            .into_task_node()
            .unwrap();

        let schema = json!({
            "type": "object",
            "properties": {"count": {"type": "integer", "minimum": 1}},
            "required": ["count"],
            "additionalProperties": false
        });
        let ok = node
            .execute(
                Inputs::from([
                    ("schema".into(), schema.clone().into()),
                    ("value".into(), json!({"count": 3}).into()),
                ]),
                &mut ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(ok.outputs["valid"], json!(true));
        assert_eq!(ok.outputs["error"], json!(""));

        let secret_bad = ValueRef::from(json!({"count": 0})).into_secret();
        let bad = node
            .execute(
                Inputs::from([
                    ("schema".into(), schema.into()),
                    ("value".into(), secret_bad),
                ]),
                &mut ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(bad.outputs["valid"], json!(false));
        assert!(bad.outputs["error"].as_str().unwrap().contains("/count"));
        assert!(bad.outputs["error"].is_secret());
    }

    #[test]
    fn prepare_terminal_tools_supports_multiple_mixed_schema_and_flow_terminal_tools() {
        let registry = NodeRegistry::from_inventory().unwrap();
        let node = registry
            .get(PREPARE_TERMINAL_TOOLS_KIND)
            .unwrap()
            .instantiate(json!({}))
            .unwrap()
            .execution
            .into_task_node()
            .unwrap();

        let flows = ValueRef::object([
            ("lookup".into(), dummy_flow()),
            ("escalate".into(), dummy_flow()),
        ]);
        let ordinary = json!({
            "lookup": {
                "description": "Look up a fact.",
                "interface": callable_interface(),
                "parameters": {"answer": {"description": "Query string", "minLength": 1}}
            }
        });
        let terminal = json!({
            "submit_answer": {
                "description": "Submit structured answer.",
                "input_schema": {
                    "type": "object",
                    "properties": {"summary": {"type": "string"}},
                    "required": ["summary"],
                    "additionalProperties": false
                }
            },
            "escalate": {
                "description": "Escalate to a human reviewer.",
                "interface": callable_interface(),
                "parameters": {"answer": {"description": "Reason for escalation", "minLength": 3}}
            }
        });

        let result = node
            .execute(
                Inputs::from([
                    ("terminal_tools".into(), terminal.into()),
                    ("tool_properties".into(), ordinary.into()),
                    ("tools".into(), flows),
                ]),
                &mut ExecutionContext::default(),
            )
            .unwrap();

        assert_eq!(
            result.outputs["terminal_names"],
            json!(["escalate", "submit_answer"])
        );
        let defs = result.outputs["tools"].as_array().unwrap();
        assert_eq!(defs.len(), 3);
        assert_eq!(defs[0]["name"], json!("lookup"));
        assert_eq!(
            defs[0]["input_schema"]["properties"]["answer"]["minLength"],
            json!(1)
        );
        assert_eq!(defs[1]["name"], json!("escalate"));
        assert_eq!(
            defs[1]["input_schema"]["properties"]["answer"]["minLength"],
            json!(3)
        );
        assert_eq!(defs[2]["name"], json!("submit_answer"));
        assert_eq!(
            result.outputs["terminal_specs"]["escalate"]["mode"],
            json!("flow")
        );
        assert_eq!(
            result.outputs["terminal_specs"]["submit_answer"]["mode"],
            json!("schema")
        );
    }

    #[test]
    fn prepare_terminal_tools_rejects_empty_collisions_and_invalid_modes() {
        let registry = NodeRegistry::from_inventory().unwrap();
        let node = registry
            .get(PREPARE_TERMINAL_TOOLS_KIND)
            .unwrap()
            .instantiate(json!({}))
            .unwrap()
            .execution
            .into_task_node()
            .unwrap();

        let cases = [
            // Empty terminal_tools
            (json!({}), json!({}), ValueRef::object([])),
            // Collides with ordinary tool_properties
            (
                json!({"dup": {"description": "done", "input_schema": {"type": "object"}}}),
                json!({"dup": {"description": "ord", "interface": callable_interface()}}),
                ValueRef::object([]),
            ),
            // Schema mode collides with tools flow map
            (
                json!({"done": {"description": "done", "input_schema": {"type": "object"}}}),
                json!({}),
                ValueRef::object([("done".into(), dummy_flow())]),
            ),
            // Flow mode missing from tools flow map
            (
                json!({"done": {"description": "done", "interface": callable_interface()}}),
                json!({}),
                ValueRef::object([]),
            ),
            // Both input_schema and interface
            (
                json!({
                    "done": {
                        "description": "done",
                        "input_schema": {"type": "object"},
                        "interface": callable_interface()
                    }
                }),
                json!({}),
                ValueRef::object([("done".into(), dummy_flow())]),
            ),
            // Non-object root schema
            (
                json!({"done": {"description": "done", "input_schema": {"type": "string"}}}),
                json!({}),
                ValueRef::object([]),
            ),
        ];

        for (terminal, ordinary, flows) in cases {
            assert!(
                node.execute(
                    Inputs::from([
                        ("terminal_tools".into(), terminal.into()),
                        ("tool_properties".into(), ordinary.into()),
                        ("tools".into(), flows),
                    ]),
                    &mut ExecutionContext::default(),
                )
                .is_err()
            );
        }
    }
}
