mod support;

extern crate mfn_core as _;
extern crate mfn_mcp as _;

use mf_compiler::{NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled};
use mf_runtime::{
    EmissionSink, ExecutionContext, Inputs, NodeExecution, NodeResult, StreamCancellation,
    StreamError, StreamExecutionSnafu, TaskNode, ValueRef, WorkflowArguments,
};
use mfn_mcp::{prepare_call_tool, prepare_list_tools};
use serde_json::json;
use std::time::{Duration, Instant};
use support::{McpMockConfig, McpMockServer, ProgressEvent, ToolOutcome};

#[derive(Default)]
struct CaptureSink {
    emissions: Vec<NodeResult>,
}

impl EmissionSink for CaptureSink {
    fn is_connected(&self) -> bool {
        true
    }

    fn send(&mut self, result: NodeResult) -> Result<(), StreamError> {
        self.emissions.push(result);
        Ok(())
    }
}

fn execute_task(
    node: &mf_runtime::PreparedNode,
    inputs: Inputs,
    context: &mut ExecutionContext,
) -> Result<NodeResult, mf_runtime::NodeExecutionError> {
    match &node.execution {
        NodeExecution::Task(task) => TaskNode::execute(&**task, inputs, context),
        NodeExecution::TaskStream(task) => TaskNode::execute(&**task, inputs, context),
        _ => panic!("expected task or task-stream node"),
    }
}

fn execute_task_stream(
    node: &mf_runtime::PreparedNode,
    inputs: Inputs,
    context: &mut ExecutionContext,
    sink: &mut dyn EmissionSink,
) -> Result<NodeResult, mf_runtime::NodeExecutionError> {
    match &node.execution {
        NodeExecution::TaskStream(task) => task.execute_with_sink(inputs, context, sink),
        _ => panic!("expected task-stream node"),
    }
}

#[test]
fn list_tools_handles_pagination_auth_custom_headers_filtering_and_routes() {
    let server = McpMockServer::start(McpMockConfig {
        require_bearer: Some("secret-token".into()),
        tool_pages: vec![
            vec![
                json!({
                    "name": "repo.search",
                    "description": "Search repositories.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"query": {"type": "string"}},
                        "required": ["query"]
                    }
                }),
                json!({
                    "name": "repo.delete",
                    "description": "Delete a repository.",
                    "inputSchema": {"type": "object"}
                }),
            ],
            vec![json!({
                "name": "issues/list",
                "title": "List issues",
                "inputSchema": {"properties": {"state": {"type": "string"}}}
            })],
        ],
        ..Default::default()
    });

    let definition = WorkflowDefinition::from_json(
        &json!({
            "version": "2026-11-28",
            "dependencies": {},
            "nodes": [
                {
                    "id": "params",
                    "kind": "builtin.parameters",
                    "config": {
                        "parameters": {
                            "token": {"type": "string", "secret": true},
                            "denied": {"type": {"list": "string"}, "secret": false},
                            "prefix": {"type": "string", "secret": false},
                            "dispatcher": {"type": "string", "secret": false}
                        }
                    }
                },
                {
                    "id": "list",
                    "kind": "builtin.mcp.list_tools",
                    "config": {
                        "endpoint": server.endpoint,
                        "token": {"$ref": "params.token"},
                        "headers": {"X-Tenant": "acme"}
                    },
                    "inputs": {
                        "denied_tools": {"$ref": "params.denied"},
                        "name_prefix": {"$ref": "params.prefix"},
                        "dispatcher": {"$ref": "params.dispatcher"}
                    }
                }
            ],
            "edges": [
                {"from_node": "params", "to_node": "list"}
            ],
            "outputs": [
                {"name": "tools", "node": "list", "port": "tools"},
                {"name": "definitions", "node": "list", "port": "definitions"},
                {"name": "name_map", "node": "list", "port": "name_map"},
                {"name": "routes", "node": "list", "port": "routes"}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let registry = NodeRegistry::from_inventory().unwrap();
    let compiled = compile_definition(&definition, &registry).unwrap();
    let flow = instantiate_compiled(&compiled, &registry).unwrap();
    let outputs = flow
        .execute_with_inputs(
            WorkflowArguments::try_from(json!({
                "params.token": "secret-token",
                "params.denied": ["repo.delete"],
                "params.prefix": "mcp_",
                "params.dispatcher": "github"
            }))
            .unwrap(),
        )
        .unwrap();

    let tools = outputs["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], json!("repo.search"));
    assert_eq!(tools[0]["exported_name"], json!("mcp_repo_search"));
    assert_eq!(tools[1]["name"], json!("issues/list"));
    assert_eq!(tools[1]["exported_name"], json!("mcp_issues_list"));
    assert_eq!(tools[1]["description"], json!("List issues"));
    assert_eq!(tools[1]["input_schema"]["type"], json!("object"));

    let defs = outputs["definitions"].as_array().unwrap();
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0]["name"], json!("mcp_repo_search"));

    assert_eq!(
        outputs["name_map"],
        json!({
            "mcp_repo_search": "repo.search",
            "mcp_issues_list": "issues/list"
        })
    );
    assert_eq!(
        outputs["routes"]["mcp_repo_search"]["dispatcher"],
        json!("github")
    );
    assert_eq!(
        outputs["routes"]["mcp_repo_search"]["tool_name"],
        json!("repo.search")
    );

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .filter(|req| req.method == "POST")
            .all(|req| req.headers.get("authorization").map(String::as_str)
                == Some("Bearer secret-token")
                && req.headers.get("x-tenant").map(String::as_str) == Some("acme"))
    );
    assert!(requests.iter().any(|req| req.method == "DELETE"));
}

#[test]
fn call_tool_streams_sse_progress_and_returns_structured_and_text_results() {
    let server = McpMockServer::start(McpMockConfig {
        call_handler: Box::new(|name, args| {
            assert_eq!(name, "build");
            assert_eq!(args, &json!({"target": "release"}));
            ToolOutcome::Sse {
                progress: vec![
                    ProgressEvent {
                        progress: 1.0,
                        total: Some(3.0),
                        message: Some("compiling".into()),
                        delay: Duration::from_millis(10),
                    },
                    ProgressEvent {
                        progress: 2.0,
                        total: Some(3.0),
                        message: Some("optimizing".into()),
                        delay: Duration::from_millis(5),
                    },
                    ProgressEvent {
                        progress: 3.0,
                        total: Some(3.0),
                        message: Some("linking".into()),
                        delay: Duration::from_millis(5),
                    },
                ],
                result: json!({
                    "content": [{"type": "text", "text": "build ok"}],
                    "structuredContent": {"artifact": "bin/app"},
                    "isError": false
                }),
            }
        }),
        ..Default::default()
    });

    let node = prepare_call_tool(json!({
        "endpoint": server.endpoint
    }))
    .unwrap();

    let mut sink = CaptureSink::default();
    let result = execute_task_stream(
        &node,
        Inputs::from([
            ("name".into(), "build".into()),
            ("arguments".into(), json!({"target": "release"}).into()),
        ]),
        &mut ExecutionContext::default(),
        &mut sink,
    )
    .unwrap();

    assert_eq!(result.outputs["status"], json!("succeeded"));
    assert_eq!(result.outputs["is_error"], json!(false));
    assert_eq!(result.outputs["content"], json!("build ok"));
    assert_eq!(
        result.outputs["structured_content"],
        json!({"artifact": "bin/app"})
    );
    assert!(result.skipped.is_empty());

    let progress_messages: Vec<&str> = sink
        .emissions
        .iter()
        .filter_map(|item| item.outputs.get("progress").and_then(ValueRef::as_str))
        .collect();
    assert!(
        progress_messages.contains(&"[1/3] compiling"),
        "expected progress emissions, got {progress_messages:?}"
    );
    assert!(
        progress_messages.contains(&"[3/3] linking"),
        "expected final progress emission flushed on completion, got {progress_messages:?}"
    );
}

#[test]
fn call_tool_surfaces_is_error_as_business_output_and_captures_server_errors_when_enabled() {
    let tool_err_server = McpMockServer::start(McpMockConfig {
        call_handler: Box::new(|_, _| {
            ToolOutcome::Json(json!({
                "content": [{"type": "text", "text": "missing file"}],
                "isError": true
            }))
        }),
        ..Default::default()
    });
    let node = prepare_call_tool(json!({"endpoint": tool_err_server.endpoint})).unwrap();
    let result = execute_task(
        &node,
        Inputs::from([("name".into(), "read".into())]),
        &mut ExecutionContext::default(),
    )
    .unwrap();
    assert_eq!(result.outputs["status"], json!("tool_error"));
    assert_eq!(result.outputs["is_error"], json!(true));
    assert_eq!(result.outputs["content"], json!("missing file"));
    assert!(result.skipped.contains("structured_content"));

    let rpc_err_server = McpMockServer::start(McpMockConfig {
        call_handler: Box::new(|_, _| ToolOutcome::JsonRpcError {
            code: -32602,
            message: "invalid params".into(),
        }),
        ..Default::default()
    });
    let strict_node = prepare_call_tool(json!({"endpoint": rpc_err_server.endpoint})).unwrap();
    assert!(
        execute_task(
            &strict_node,
            Inputs::from([("name".into(), "read".into())]),
            &mut ExecutionContext::default(),
        )
        .is_err()
    );

    let capture_node = prepare_call_tool(json!({
        "endpoint": rpc_err_server.endpoint,
        "capture_errors": true
    }))
    .unwrap();
    let captured = execute_task(
        &capture_node,
        Inputs::from([("name".into(), "read".into())]),
        &mut ExecutionContext::default(),
    )
    .unwrap();
    assert_eq!(captured.outputs["status"], json!("tool_error"));
    assert_eq!(captured.outputs["is_error"], json!(true));
    assert!(
        captured.outputs["content"]
            .as_str()
            .unwrap()
            .contains("invalid params")
    );
}

#[test]
fn redirect_and_timeout_are_rejected_cleanly() {
    let redirect_server = McpMockServer::start(McpMockConfig {
        init_redirect: Some("http://127.0.0.1:9/evil".into()),
        ..Default::default()
    });
    let node = prepare_list_tools(json!({"endpoint": redirect_server.endpoint})).unwrap();
    assert!(execute_task(&node, Inputs::new(), &mut ExecutionContext::default()).is_err());

    let slow_server = McpMockServer::start(McpMockConfig {
        init_delay: Duration::from_millis(400),
        call_handler: Box::new(|_, _| ToolOutcome::Delay {
            duration: Duration::from_secs(5),
            result: json!({"content": [{"type": "text", "text": "late"}]}),
        }),
        ..Default::default()
    });
    let list_node = prepare_list_tools(json!({
        "endpoint": slow_server.endpoint,
        "timeout_ms": 150
    }))
    .unwrap();
    let list_err =
        execute_task(&list_node, Inputs::new(), &mut ExecutionContext::default()).unwrap_err();
    assert!(
        list_err.to_string().contains("timed out after 150 ms"),
        "{list_err}"
    );

    let mut pre_ctx = ExecutionContext::default();
    let pre_cancel = StreamCancellation::default();
    pre_cancel.cancel(
        StreamExecutionSnafu {
            message: "cancelled list",
        }
        .build(),
    );
    pre_ctx.set_cancellation(pre_cancel);
    let cancelled = execute_task(&list_node, Inputs::new(), &mut pre_ctx).unwrap_err();
    assert!(
        cancelled.to_string().contains("cancelled list"),
        "{cancelled}"
    );

    let fast_server = McpMockServer::start(McpMockConfig {
        session_id: None,
        call_handler: Box::new(|_, _| ToolOutcome::Delay {
            duration: Duration::from_secs(5),
            result: json!({"content": [{"type": "text", "text": "late"}]}),
        }),
        ..Default::default()
    });
    let list_no_routes = prepare_list_tools(json!({"endpoint": fast_server.endpoint})).unwrap();
    let list_res = execute_task(
        &list_no_routes,
        Inputs::new(),
        &mut ExecutionContext::default(),
    )
    .unwrap();
    assert!(list_res.skipped.contains("routes"));

    let auth_server = McpMockServer::start(McpMockConfig {
        require_bearer: Some("expected-secret".into()),
        ..Default::default()
    });
    let unauth_node = prepare_list_tools(json!({"endpoint": auth_server.endpoint})).unwrap();
    assert!(
        execute_task(
            &unauth_node,
            Inputs::new(),
            &mut ExecutionContext::default()
        )
        .is_err()
    );

    let node = prepare_call_tool(json!({
        "endpoint": fast_server.endpoint,
        "timeout_ms": 5000
    }))
    .unwrap();
    let started = Instant::now();
    let err = execute_task(
        &node,
        Inputs::from([
            ("name".into(), "slow".into()),
            ("timeout_ms".into(), 200u64.into()),
        ]),
        &mut ExecutionContext::default(),
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(err.to_string().contains("timed out after 200 ms"), "{err}");
}

#[test]
fn pre_cancelled_and_mid_flight_cancellation_unwind_promptly_even_with_capture_errors() {
    let server = McpMockServer::start(McpMockConfig {
        call_handler: Box::new(|_, _| ToolOutcome::Delay {
            duration: Duration::from_secs(5),
            result: json!({"content": [{"type": "text", "text": "never"}]}),
        }),
        ..Default::default()
    });
    let node = prepare_call_tool(json!({
        "endpoint": server.endpoint,
        "capture_errors": true
    }))
    .unwrap();

    // 1. Pre-cancelled context must fail immediately without making any HTTP request.
    let mut pre_ctx = ExecutionContext::default();
    let pre_cancel = StreamCancellation::default();
    pre_cancel.cancel(
        StreamExecutionSnafu {
            message: "cancelled before start",
        }
        .build(),
    );
    pre_ctx.set_cancellation(pre_cancel);
    let started = Instant::now();
    let err = execute_task(
        &node,
        Inputs::from([("name".into(), "slow".into())]),
        &mut pre_ctx,
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_millis(100));
    assert!(err.to_string().contains("cancelled before start"), "{err}");
    assert!(server.requests().is_empty());

    // 2. Mid-flight cancellation must unwind well inside the 2s supervisor budget and never be swallowed.
    let mut ctx = ExecutionContext::default();
    let cancel = StreamCancellation::default();
    ctx.set_cancellation(cancel.clone());
    let trigger = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        trigger.cancel(
            StreamExecutionSnafu {
                message: "interrupt during mcp call",
            }
            .build(),
        );
    });

    let started = Instant::now();
    let err = execute_task(
        &node,
        Inputs::from([("name".into(), "slow".into())]),
        &mut ctx,
    )
    .unwrap_err();
    handle.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "mid-flight cancellation took {:?}",
        started.elapsed()
    );
    assert!(
        err.to_string().contains("interrupt during mcp call"),
        "{err}"
    );
}
