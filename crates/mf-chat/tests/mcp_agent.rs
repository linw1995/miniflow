#![cfg(unix)]

#[path = "common/tool_values.rs"]
mod tool_values;

extern crate mf_chat as _;
extern crate mfn_code as _;
extern crate mfn_core as _;
extern crate mfn_llm as _;
extern crate mfn_mcp as _;

use mf_compiler::{
    NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled, instantiate_stream,
};
use mf_runtime::{FlowRuntime, StreamOptions, WorkflowArguments};
use mfn_llm::test_support::{Reply, Server as LlmServer};
use mfn_mcp::test_support::{McpMockConfig, McpMockServer, ProgressEvent, ToolOutcome};
use serde_json::{Value, json};
use std::time::Duration;
use tool_values::{crates_dir, local_dependencies, select_local_sources};

fn model_tool_calls(calls: Value) -> Reply {
    let mut indexed = calls;
    for (index, item) in indexed.as_array_mut().unwrap().iter_mut().enumerate() {
        item["index"] = json!(index);
    }
    let usage = json!({"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3});
    let chunk = json!({
        "id": "mcp-agent-turn",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "example-model",
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": indexed},
            "finish_reason": null
        }]
    });
    let finish = json!({
        "id": "mcp-agent-turn",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "example-model",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }],
        "usage": usage
    });
    let mut reply = Reply::stream_text("");
    reply.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
    reply
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": arguments.to_string()
        }
    })
}

fn hybrid_mcp_agent(mcp_endpoint: &str, name_prefix: &str) -> WorkflowDefinition {
    let calculator_body: Value = serde_json::from_str(include_str!(
        "../../../examples/agent-calculator/calculator.json"
    ))
    .unwrap();
    let mcp_dispatcher_body: Value =
        serde_json::from_str(include_str!("../../../examples/agent-mcp/call.json")).unwrap();

    let mut value = json!({
        "version": "2026-11-28",
        "dependencies": {},
        "flows": {
            "agent": {"builtin": "mf-chat.agent"}
        },
        "nodes": [
            {
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "messages": {"type": {"list": "object"}},
                        "mcp_endpoint": {"type": "string", "default": mcp_endpoint, "secret": false},
                        "mcp_token": {"type": "string", "default": "synthetic-mcp-token"},
                        "mcp_prefix": {"type": "string", "default": name_prefix, "secret": false},
                        "model": {"type": "string", "default": "example-model", "secret": false},
                        "base_url": {"type": "string", "secret": false},
                        "api_key": {"type": "string"}
                    }
                }
            },
            {
                "id": "dispatcher_key",
                "kind": "builtin.constant",
                "config": {"value": "mcp_docs"}
            },
            {
                "id": "discover",
                "kind": "builtin.mcp.list_tools",
                "config": {
                    "endpoint": {"$ref": "params.mcp_endpoint"},
                    "token": {"$ref": "params.mcp_token"}
                },
                "inputs": {
                    "name_prefix": {"$ref": "params.mcp_prefix"},
                    "dispatcher": {"$ref": "dispatcher_key.value"}
                }
            },
            {
                "id": "calculator",
                "kind": "builtin.constant",
                "config": {"type": "flow", "value": calculator_body}
            },
            {
                "id": "calculator_desc",
                "kind": "builtin.constant",
                "config": {"value": "Calculate with two numbers."}
            },
            {
                "id": "calculator_props",
                "kind": "builtin.object",
                "config": {"fields": {"description": "string", "interface": "object"}},
                "inputs": {
                    "description": {"$ref": "calculator_desc.value"},
                    "interface": {"$ref": "calculator.properties"}
                }
            },
            {
                "id": "mcp_dispatcher",
                "kind": "builtin.constant",
                "config": {
                    "type": "flow",
                    "value": mcp_dispatcher_body,
                    "inputs": {
                        "endpoint": {"$ref": "params.mcp_endpoint"},
                        "token": {"$ref": "params.mcp_token"}
                    }
                }
            },
            {
                "id": "tools",
                "kind": "builtin.object",
                "config": {"fields": {"calculator": "flow", "mcp_docs": "flow"}},
                "inputs": {
                    "calculator": {"$ref": "calculator.value"},
                    "mcp_docs": {"$ref": "mcp_dispatcher.value"}
                }
            },
            {
                "id": "tool_properties",
                "kind": "builtin.object",
                "config": {"fields": {"calculator": "object"}},
                "inputs": {
                    "calculator": {"$ref": "calculator_props.value"}
                }
            },
            {
                "id": "agent",
                "kind": "workflow.call",
                "config": {"flow": "agent"},
                "inputs": {
                    "params.messages": {"$ref": "params.messages"},
                    "params.tools": {"$ref": "tools.value"},
                    "params.tool_properties": {"$ref": "tool_properties.value"},
                    "params.dynamic_tools": {"$ref": "discover.definitions"},
                    "params.dynamic_tool_routes": {"$ref": "discover.routes"},
                    "params.model": {"$ref": "params.model"},
                    "params.base_url": {"$ref": "params.base_url"},
                    "params.api_key": {"$ref": "params.api_key"}
                }
            }
        ],
        "edges": [
            {"from_node": "params", "to_node": "discover"},
            {"from_node": "params", "to_node": "mcp_dispatcher"}
        ],
        "outputs": [
            {"name": "tool_output", "node": "agent", "port": "tool_output", "optional": true},
            {"name": "answer", "node": "agent", "port": "answer", "optional": true},
            {"name": "status", "node": "agent", "port": "status"},
            {"name": "text", "node": "agent", "port": "text"},
            {"name": "messages", "node": "agent", "port": "messages"}
        ]
    });

    let mut dependencies = local_dependencies();
    dependencies["mcp"] =
        json!({"package": "mfn-mcp", "path": crates_dir().join("builtin-nodes/mcp")});
    select_local_sources(&mut value, &dependencies);
    serde_json::from_value(value).unwrap()
}

#[test]
fn agent_combines_static_flow_tools_and_streamable_http_mcp_tools_with_progress_and_validation() {
    let mcp = McpMockServer::start(McpMockConfig {
        require_bearer: Some("synthetic-mcp-token".into()),
        tool_pages: vec![vec![
            json!({
                "name": "docs.search",
                "description": "Search project docs.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "docs.build",
                "description": "Build docs with progress.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "section": {"type": "string"},
                        // Regression test: deeply nested JSON Schemas (>16 levels, e.g. SigNoz MCP)
                        // must pass through `merge_tools` and `tool-uses` CEL validation.
                        "groups": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "mappers": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "config": {
                                                    "type": "object",
                                                    "properties": {
                                                        "sources": {
                                                            "type": "array",
                                                            "items": {
                                                                "type": "object",
                                                                "properties": {
                                                                    "context": {"type": "string"}
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "required": ["section"]
                }
            }),
        ]],
        call_handler: Box::new(|name, args| match name {
            "docs.search" => {
                let query = args["query"].as_str().unwrap_or("");
                if query == "missing" {
                    ToolOutcome::Json(json!({
                        "content": [{"type": "text", "text": "no docs matched"}],
                        "isError": true
                    }))
                } else {
                    ToolOutcome::Json(json!({
                        "content": [{"type": "text", "text": format!("matched: {query}")}],
                        "isError": false
                    }))
                }
            }
            "docs.build" => ToolOutcome::Sse {
                progress: vec![ProgressEvent {
                    progress: 1.0,
                    total: Some(1.0),
                    message: Some("rendered".into()),
                    delay: Duration::from_millis(10),
                }],
                result: json!({
                    "content": [{"type": "text", "text": "built ok"}],
                    "isError": false
                }),
            },
            other => ToolOutcome::JsonRpcError {
                code: -32601,
                message: format!("unknown tool {other}"),
            },
        }),
        ..Default::default()
    });

    let llm = LlmServer::start(vec![
        // Round 1: call local static tool + invalid MCP args (caught by JSON Schema) + MCP isError
        model_tool_calls(json!([
            call(
                "c1",
                "calculator",
                json!({"operation": "add", "left": 2, "right": 3})
            ),
            call("c2", "mcp_docs_search", json!({"unexpected": 1})),
            call("c3", "mcp_docs_search", json!({"query": "missing"}))
        ])),
        // Round 2: recover and call valid MCP search + streaming progress MCP build
        model_tool_calls(json!([
            call("c4", "mcp_docs_search", json!({"query": "mcp"})),
            call("c5", "mcp_docs_build", json!({"section": "intro"}))
        ])),
        Reply::stream_text("Sum is 5, search matched mcp, and docs built ok."),
    ]);

    let mut definition = hybrid_mcp_agent(&mcp.endpoint, "mcp_");
    definition.execution = Some(Default::default());
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let prepared = instantiate_stream(&plan, &registry).unwrap();

    let instance = FlowRuntime::default()
        .start_stream(
            prepared,
            StreamOptions {
                arguments: WorkflowArguments::try_from(json!({
                    "params.messages": [{"role": "user", "content": "Run calc and MCP docs tools."}],
                    "params.base_url": llm.base_url,
                    "params.api_key": "synthetic-model-key"
                }))
                .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();

    let mut records = Vec::new();
    while let Some(output) = instance.recv().unwrap() {
        records.push(serde_json::to_value(output.outputs).unwrap());
    }

    let progress_updates: Vec<&Value> = records
        .iter()
        .filter_map(|record| record.get("tool_output"))
        .collect();
    assert!(
        progress_updates.iter().any(|update| {
            update["context"]["tool_call_id"] == "c5"
                && update["context"]["name"] == "mcp_docs_build"
                && update["value"] == "[1/1] rendered"
        }),
        "expected forwarded MCP progress update, got {progress_updates:?}"
    );

    let terminal = records
        .iter()
        .find(|record| record.get("status").is_some())
        .unwrap();
    assert_eq!(terminal["status"], "succeeded");
    assert_eq!(
        terminal["text"],
        "Sum is 5, search matched mcp, and docs built ok."
    );
    let serialized = terminal.to_string();
    assert!(!serialized.contains("synthetic-mcp-token"));
    assert!(!serialized.contains("synthetic-model-key"));

    let llm_requests = llm.requests();
    assert_eq!(llm_requests.len(), 3);
    let advertised_names: Vec<&str> = llm_requests[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        advertised_names,
        vec!["calculator", "mcp_docs_search", "mcp_docs_build"]
    );

    // Ensure invalid MCP args (c2) were rejected locally by JSON Schema without calling the MCP server.
    let tool_messages: Vec<&Value> = llm_requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|msg| msg["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 3);
    assert!(
        tool_messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("error")
    );
    assert_eq!(
        serde_json::from_str::<Value>(tool_messages[2]["content"].as_str().unwrap()).unwrap(),
        json!({"content": "no docs matched", "is_error": true})
    );

    let mcp_tool_calls: Vec<String> = mcp
        .requests()
        .into_iter()
        .filter_map(|req| req.body)
        .filter(|body| body.get("method").and_then(Value::as_str) == Some("tools/call"))
        .map(|body| {
            body.pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(mcp_tool_calls.len(), 3);
    assert!(mcp_tool_calls.contains(&"docs.search".to_owned()));
    assert!(mcp_tool_calls.contains(&"docs.build".to_owned()));
}

#[test]
fn agent_rejects_dynamic_tool_colliding_with_static_tool_before_model_request() {
    let mcp = McpMockServer::start(McpMockConfig {
        require_bearer: Some("synthetic-mcp-token".into()),
        tool_pages: vec![vec![json!({
            "name": "calculator",
            "description": "Colliding tool name.",
            "inputSchema": {"type": "object"}
        })]],
        ..Default::default()
    });
    let llm = LlmServer::start(vec![]);

    let mut definition = hybrid_mcp_agent(&mcp.endpoint, "");
    definition
        .outputs
        .retain(|out| !matches!(out.name.as_ref(), "tool_output" | "answer"));
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let err = flow
        .execute_with_inputs(
            WorkflowArguments::try_from(json!({
                "params.messages": [{"role": "user", "content": "hello"}],
                "params.base_url": llm.base_url,
                "params.api_key": "synthetic-model-key"
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("not collide with static tools"),
        "{err}"
    );
    assert!(llm.requests().is_empty());
}

#[test]
fn documented_mcp_examples_resolve_and_compile() {
    let examples_dir = crates_dir().parent().unwrap().join("examples");
    let registry = NodeRegistry::from_inventory().unwrap();
    for file in ["mcp-call.json", "chat-mcp-flow.json"] {
        let loaded = mf_compiler::load_workflow(&examples_dir.join(file)).unwrap();
        let compiled =
            mf_compiler::compile_resolved_definition(&loaded.definition, &registry).unwrap();
        let _ = instantiate_stream(&compiled, &registry).unwrap();
    }
}
