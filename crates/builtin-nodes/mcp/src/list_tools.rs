use crate::{
    DeadlineRangeSnafu, DuplicateToolNameSnafu, EncodePayloadSnafu, ExportedNameCollisionSnafu,
    InvalidInputSnafu, InvalidResponseSnafu, LIST_TOOLS_FINISHED_EVENT, LIST_TOOLS_STARTED_EVENT,
    McpExecutionError, PreparedConfig, RequestTimeoutSnafu, ServiceCallSnafu,
    client::{McpClient, close_service},
    sanitize_endpoint_for_telemetry, transport,
};
use mf_runtime::{
    ExecutionContext, FutureExecutionError, NodeBuildError, NodeExecutionError, NodeFactory,
    NodeMetadata, NodeRegistration, NodeValue, PreparedNode, TypedNodeResult, TypedTaskNode,
    ValueRef,
};
use serde_json::{Map, Value};
use snafu::{IntoError, OptionExt, ResultExt, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

pub const LIST_TOOLS_KIND: &str = "builtin.mcp.list_tools";

const MAX_TOOL_NAME_LEN: usize = 64;

#[derive(Clone, Debug, Default, NodeValue)]
pub struct ListToolsInputs {
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
    pub name_prefix: Option<String>,
    pub dispatcher: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct McpToolInfo {
    pub name: String,
    pub exported_name: String,
    pub title: Option<String>,
    pub description: String,
    pub input_schema: ValueRef,
    pub output_schema: Option<ValueRef>,
    pub annotations: Option<ValueRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: ValueRef,
}

#[derive(Clone, Debug, PartialEq, Eq, NodeValue)]
pub struct McpToolRoute {
    pub dispatcher: String,
    pub tool_name: String,
    pub input_schema: ValueRef,
}

#[derive(Clone, Debug, NodeValue)]
pub struct ListToolsOutputs {
    pub tools: Vec<McpToolInfo>,
    pub definitions: Vec<McpToolDefinition>,
    pub name_map: BTreeMap<String, String>,
    pub routes: Option<BTreeMap<String, McpToolRoute>>,
}

struct ListToolsNode {
    config: PreparedConfig,
    client: McpClient,
}

impl ListToolsNode {
    fn validate(inputs: &ListToolsInputs) -> Result<(), McpExecutionError> {
        if let Some(allowed) = &inputs.allowed_tools {
            for (index, name) in allowed.iter().enumerate() {
                ensure!(
                    !name.trim().is_empty(),
                    InvalidInputSnafu {
                        path: format!("/allowed_tools/{index}"),
                        requirement: "nonblank MCP tool names",
                    }
                );
            }
        }
        if let Some(denied) = &inputs.denied_tools {
            for (index, name) in denied.iter().enumerate() {
                ensure!(
                    !name.trim().is_empty(),
                    InvalidInputSnafu {
                        path: format!("/denied_tools/{index}"),
                        requirement: "nonblank MCP tool names",
                    }
                );
            }
        }
        if let Some(prefix) = &inputs.name_prefix {
            ensure!(
                prefix.len() < MAX_TOOL_NAME_LEN
                    && prefix
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
                InvalidInputSnafu {
                    path: "/name_prefix",
                    requirement: "at most 63 ASCII letters, digits, underscores, or hyphens",
                }
            );
        }
        if let Some(dispatcher) = &inputs.dispatcher {
            ensure!(
                !dispatcher.trim().is_empty(),
                InvalidInputSnafu {
                    path: "/dispatcher",
                    requirement: "a nonblank dispatcher route key",
                }
            );
        }
        Ok(())
    }
}

impl TypedTaskNode for ListToolsNode {
    type Input = ListToolsInputs;
    type Output = ListToolsOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        Self::validate(&inputs)?;
        let origin = Instant::now();
        let resolved = self
            .config
            .resolve(context)
            .map_err(McpExecutionError::from)?;
        let timeout_ms = resolved.timeout_ms;
        let deadline = origin
            .checked_add(Duration::from_millis(timeout_ms))
            .context(DeadlineRangeSnafu)?;
        let request_limit = |source| -> NodeExecutionError {
            match source {
                FutureExecutionError::DeadlineExceeded => RequestTimeoutSnafu {
                    operation: "list_tools",
                    timeout_ms,
                }
                .into_error(source)
                .into(),
                other => other.into(),
            }
        };
        context
            .check_future_limits(Some(deadline))
            .map_err(request_limit)?;

        let call_id = uuid::Uuid::new_v4().to_string();
        let endpoint_label = sanitize_endpoint_for_telemetry(&resolved.endpoint);
        mf_telemetry::events::record(
            LIST_TOOLS_STARTED_EVENT,
            serde_json::json!({
                "call_id": call_id,
                "endpoint": endpoint_label,
            }),
        );

        let future = transport::bind(async {
            let service = self.client.connect(&resolved, "list_tools", None).await?;
            let result = service
                .peer()
                .list_all_tools()
                .await
                .context(ServiceCallSnafu {
                    operation: "list_tools",
                });
            close_service(service).await;
            result
        })?;

        let raw_tools = match context.execute_future(future, Some(deadline)) {
            Ok(Ok(tools)) => {
                context
                    .check_future_limits(Some(deadline))
                    .map_err(request_limit)?;
                tools
            }
            Ok(Err(error)) => {
                mf_telemetry::events::record(
                    LIST_TOOLS_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "error": error.to_string(),
                    }),
                );
                return Err(error.into());
            }
            Err(limit_error) => {
                let err = request_limit(limit_error);
                mf_telemetry::events::record(
                    LIST_TOOLS_FINISHED_EVENT,
                    serde_json::json!({
                        "call_id": call_id,
                        "endpoint": endpoint_label,
                        "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "error": err.to_string(),
                    }),
                );
                return Err(err);
            }
        };

        let outputs = project_tools(raw_tools, &inputs)?;
        mf_telemetry::events::record(
            LIST_TOOLS_FINISHED_EVENT,
            serde_json::json!({
                "call_id": call_id,
                "endpoint": endpoint_label,
                "tool_count": outputs.tools.len(),
                "duration_ms": u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX),
            }),
        );

        let mut skipped = BTreeSet::new();
        if outputs.routes.is_none() {
            skipped.insert("routes".into());
        }
        Ok(TypedNodeResult {
            outputs,
            skipped,
            loop_summary: None,
        })
    }
}

pub fn project_tools(
    raw_tools: Vec<rmcp::model::Tool>,
    inputs: &ListToolsInputs,
) -> Result<ListToolsOutputs, McpExecutionError> {
    let allowed: Option<BTreeSet<&str>> = inputs
        .allowed_tools
        .as_ref()
        .map(|items| items.iter().map(String::as_str).collect());
    let denied: BTreeSet<&str> = inputs
        .denied_tools
        .as_ref()
        .map(|items| items.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let prefix = inputs.name_prefix.as_deref().unwrap_or("");

    let mut seen_original = BTreeSet::new();
    let mut name_map = BTreeMap::new();
    let mut tools = Vec::new();
    let mut definitions = Vec::new();
    let mut routes = inputs.dispatcher.as_ref().map(|_| BTreeMap::new());

    for tool in raw_tools {
        let original = tool.name.into_owned();
        ensure!(
            !original.trim().is_empty(),
            InvalidResponseSnafu {
                operation: "list_tools",
                requirement: "nonblank MCP tool names",
            }
        );
        ensure!(
            seen_original.insert(original.clone()),
            DuplicateToolNameSnafu { name: original }
        );

        if let Some(allowed) = &allowed
            && !allowed.contains(original.as_str())
        {
            continue;
        }
        if denied.contains(original.as_str()) {
            continue;
        }

        let exported_name = normalize_exported_name(prefix, &original)?;
        if let Some(existing) = name_map.insert(exported_name.clone(), original.clone()) {
            return ExportedNameCollisionSnafu {
                exported: exported_name,
                first: existing,
                second: original,
            }
            .fail();
        }

        let input_schema = normalize_input_schema(tool.input_schema.as_ref())?;
        let output_schema = tool
            .output_schema
            .map(|schema| ValueRef::from(Value::Object(schema.as_ref().clone())));
        let annotations = tool
            .annotations
            .map(|ann| serde_json::to_value(ann).map(ValueRef::from))
            .transpose()
            .context(EncodePayloadSnafu {
                operation: "list_tools",
            })?;
        let description = tool
            .description
            .map(|desc| desc.into_owned())
            .or_else(|| tool.title.clone())
            .unwrap_or_default();

        definitions.push(McpToolDefinition {
            name: exported_name.clone(),
            description: description.clone(),
            input_schema: input_schema.clone(),
        });
        if let (Some(route_map), Some(dispatcher)) = (routes.as_mut(), inputs.dispatcher.as_ref()) {
            route_map.insert(
                exported_name.clone(),
                McpToolRoute {
                    dispatcher: dispatcher.clone(),
                    tool_name: original.clone(),
                    input_schema: input_schema.clone(),
                },
            );
        }
        tools.push(McpToolInfo {
            name: original,
            exported_name,
            title: tool.title,
            description,
            input_schema,
            output_schema,
            annotations,
        });
    }

    Ok(ListToolsOutputs {
        tools,
        definitions,
        name_map,
        routes,
    })
}

fn normalize_exported_name(prefix: &str, original: &str) -> Result<String, McpExecutionError> {
    let mut sanitized = String::with_capacity(prefix.len() + original.len());
    sanitized.push_str(prefix);
    for ch in original.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    ensure!(
        !sanitized.is_empty() && sanitized.len() <= MAX_TOOL_NAME_LEN,
        InvalidResponseSnafu {
            operation: "list_tools",
            requirement: "exported tool names between 1 and 64 ASCII characters",
        }
    );
    Ok(sanitized)
}

fn normalize_input_schema(schema: &Map<String, Value>) -> Result<ValueRef, McpExecutionError> {
    let mut normalized = schema.clone();
    match normalized.get("type") {
        Some(Value::String(kind)) if kind == "object" => {}
        None => {
            normalized.insert("type".into(), Value::String("object".into()));
        }
        Some(_) => {
            return InvalidResponseSnafu {
                operation: "list_tools",
                requirement: "an object JSON Schema with `type: \"object\"`",
            }
            .fail();
        }
    }
    Ok(ValueRef::from(Value::Object(normalized)))
}

pub fn prepare_list_tools(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ListToolsNode {
            config,
            client: McpClient::default(),
        },
        metadata,
    )
}

inventory::submit! {
    NodeRegistration {
        kind: LIST_TOOLS_KIND,
        factory: NodeFactory::Plain(prepare_list_tools),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::ValueType;
    use rmcp::model::Tool;
    use serde_json::json;
    use std::sync::Arc;

    fn sample_tool(name: &str, schema: Value) -> Tool {
        let obj = schema.as_object().unwrap().clone();
        Tool::new(name.to_owned(), format!("Tool {name}"), Arc::new(obj))
    }

    #[test]
    fn ports_reflect_optional_filters_and_routes() {
        let inputs = ListToolsInputs::ports();
        assert!(inputs.iter().all(|port| !port.required));
        let outputs = ListToolsOutputs::ports();
        let routes = outputs.iter().find(|p| p.name == "routes").unwrap();
        assert!(!routes.required);
        assert_eq!(
            routes.value_type,
            ValueType::Map(Box::new(ValueType::Object))
        );
    }

    #[test]
    fn project_tools_filters_sanitizes_and_builds_routes() {
        let tools = vec![
            sample_tool(
                "github.search_issues",
                json!({"properties": {"query": {"type": "string"}}}),
            ),
            sample_tool("ignored.tool", json!({"type": "object"})),
        ];
        let outputs = project_tools(
            tools,
            &ListToolsInputs {
                allowed_tools: None,
                denied_tools: Some(vec!["ignored.tool".into()]),
                name_prefix: Some("gh_".into()),
                dispatcher: Some("github".into()),
            },
        )
        .unwrap();
        assert_eq!(outputs.tools.len(), 1);
        assert_eq!(outputs.tools[0].exported_name, "gh_github_search_issues");
        assert_eq!(outputs.tools[0].input_schema["type"], json!("object"));
        assert_eq!(
            outputs
                .name_map
                .get("gh_github_search_issues")
                .map(String::as_str),
            Some("github.search_issues")
        );
        let routes = outputs.routes.unwrap();
        let route = &routes["gh_github_search_issues"];
        assert_eq!(route.dispatcher, "github");
        assert_eq!(route.tool_name, "github.search_issues");
    }

    #[test]
    fn project_tools_rejects_sanitized_name_collisions_and_non_object_schemas() {
        let collision = project_tools(
            vec![
                sample_tool("a.b", json!({"type": "object"})),
                sample_tool("a/b", json!({"type": "object"})),
            ],
            &ListToolsInputs::default(),
        );
        assert!(matches!(
            collision,
            Err(McpExecutionError::ExportedNameCollision { .. })
        ));

        let bad_schema = project_tools(
            vec![sample_tool("bad", json!({"type": "string"}))],
            &ListToolsInputs::default(),
        );
        assert!(matches!(
            bad_schema,
            Err(McpExecutionError::InvalidResponse { .. })
        ));

        let blank_name = project_tools(
            vec![sample_tool("   ", json!({"type": "object"}))],
            &ListToolsInputs::default(),
        );
        assert!(matches!(
            blank_name,
            Err(McpExecutionError::InvalidResponse { .. })
        ));

        let duplicate = project_tools(
            vec![
                sample_tool("dup", json!({"type": "object"})),
                sample_tool("dup", json!({"type": "object"})),
            ],
            &ListToolsInputs::default(),
        );
        assert!(matches!(
            duplicate,
            Err(McpExecutionError::DuplicateToolName { .. })
        ));

        let overlong = project_tools(
            vec![sample_tool(&"a".repeat(65), json!({"type": "object"}))],
            &ListToolsInputs::default(),
        );
        assert!(matches!(
            overlong,
            Err(McpExecutionError::InvalidResponse { .. })
        ));
    }

    #[test]
    fn validate_inputs_and_allowed_filter_cover_edge_cases() {
        for invalid in [
            ListToolsInputs {
                allowed_tools: Some(vec![" ".into()]),
                ..Default::default()
            },
            ListToolsInputs {
                denied_tools: Some(vec!["".into()]),
                ..Default::default()
            },
            ListToolsInputs {
                name_prefix: Some("bad prefix!".into()),
                ..Default::default()
            },
            ListToolsInputs {
                name_prefix: Some("a".repeat(64)),
                ..Default::default()
            },
            ListToolsInputs {
                dispatcher: Some("  ".into()),
                ..Default::default()
            },
        ] {
            assert!(ListToolsNode::validate(&invalid).is_err(), "{invalid:?}");
        }

        let mut annotated = sample_tool("keep", json!({"type": "object"}));
        annotated.annotations = Some(rmcp::model::ToolAnnotations::new().read_only(true));
        let outputs = project_tools(
            vec![annotated, sample_tool("skip", json!({"type": "object"}))],
            &ListToolsInputs {
                allowed_tools: Some(vec!["keep".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(outputs.tools.len(), 1);
        assert_eq!(outputs.tools[0].name, "keep");
        assert!(outputs.tools[0].annotations.is_some());
        assert!(outputs.routes.is_none());
        let cloned = outputs.clone();
        assert_eq!(cloned.tools, outputs.tools);
        assert_eq!(cloned.definitions, outputs.definitions);
        assert!(!format!("{cloned:?}").is_empty());
    }
}
