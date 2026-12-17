#![cfg(unix)]

#[path = "common/tool_values.rs"]
mod tool_values;

extern crate mfn_code as _;
extern crate mfn_core as _;

use mf_compiler::{
    NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled, instantiate_stream,
};
use mf_runtime::{ExecutionContext, FlowRuntime, StreamOptions, WorkflowArguments};
use mfn_llm::{
    ChatMessage, TranscriptMode,
    test_support::{Reply, Server},
    validate_transcript,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tool_values::{FlowTool, local_dependencies, select_local_sources};

fn edge(node: &str, port: &str) -> Value {
    json!({"$ref": format!("{node}.{port}")})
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

fn tool_reply(calls: Value, stream: bool) -> Reply {
    let usage = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
    if stream {
        let mut indexed = calls;
        for (index, item) in indexed.as_array_mut().unwrap().iter_mut().enumerate() {
            item["index"] = json!(index);
        }
        let chunk = json!({
            "id": "terminal-agent-test",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "example-model",
            "choices": [{"index": 0, "delta": {"tool_calls": indexed}, "finish_reason": null}]
        });
        let finish = json!({
            "id": "terminal-agent-test",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "example-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": usage
        });
        let mut reply = Reply::stream_text("");
        reply.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        reply
    } else {
        Reply::json(json!({
            "id": "terminal-agent-test",
            "object": "chat.completion",
            "created": 0,
            "model": "example-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null, "tool_calls": calls},
                "finish_reason": "tool_calls"
            }],
            "usage": usage
        }))
    }
}

fn calculator_body() -> WorkflowDefinition {
    WorkflowDefinition::from_json(include_str!(
        "../../../examples/agent-calculator/calculator.json"
    ))
    .unwrap()
}

fn escalate_flow_body() -> WorkflowDefinition {
    WorkflowDefinition::from_json(
        &json!({
            "version": "2026-11-28",
            "dependencies": {},
            "nodes": [
                {
                    "id": "params",
                    "kind": "builtin.parameters",
                    "config": {
                        "parameters": {
                            "reason": {"type": "string", "secret": false}
                        }
                    }
                },
                {
                    "id": "check",
                    "kind": "builtin.code",
                    "config": {
                        "language": "cel",
                        "inputs": {"reason": "string"},
                        "code": {
                            "valid": "reason.contains('INC-')",
                            "escalated": "true",
                            "reason": "reason",
                            "error": "reason.contains('INC-') ? '' : 'reason must include an INC- ticket reference'"
                        }
                    },
                    "inputs": {
                        "reason": {"$ref": "params.reason"}
                    }
                },
                {
                    "id": "route",
                    "kind": "builtin.if_else",
                    "config": {
                        "branches": [{
                            "id": "ok",
                            "condition": {
                                "source": {"output": "check.valid", "path": ""},
                                "operator": "eq",
                                "value": true
                            }
                        }]
                    }
                },
                {
                    "id": "accepted_escalated",
                    "kind": "builtin.identity",
                    "inputs": {"input": {"$ref": "check.escalated"}}
                },
                {
                    "id": "accepted_reason",
                    "kind": "builtin.identity",
                    "inputs": {"input": {"$ref": "check.reason"}}
                },
                {
                    "id": "rejected_error",
                    "kind": "builtin.identity",
                    "inputs": {"input": {"$ref": "check.error"}}
                }
            ],
            "edges": [
                {"from_node": "check", "to_node": "route"},
                {"from_node": "route", "from_output": "ok", "to_node": "accepted_escalated"},
                {"from_node": "route", "from_output": "ok", "to_node": "accepted_reason"},
                {"from_node": "route", "from_output": "else", "to_node": "rejected_error"}
            ],
            "outputs": [
                {"name": "escalated", "node": "accepted_escalated", "port": "value", "optional": true},
                {"name": "reason", "node": "accepted_reason", "port": "value", "optional": true},
                {"name": "error", "node": "rejected_error", "port": "value", "optional": true}
            ]
        })
        .to_string(),
    )
    .unwrap()
}

struct TerminalAgentSpec {
    ordinary_flows: BTreeMap<String, (WorkflowDefinition, String, Value)>,
    schema_terminals: BTreeMap<String, (String, Value)>,
    flow_terminals: BTreeMap<String, (WorkflowDefinition, String, Value)>,
}

fn build_terminal_agent_workflow(spec: TerminalAgentSpec) -> WorkflowDefinition {
    let dependencies = local_dependencies();
    let mut nodes = Vec::new();
    let mut flow_fields = BTreeMap::new();
    let mut flow_inputs = BTreeMap::new();
    let mut ordinary_fields = BTreeMap::new();
    let mut ordinary_inputs = BTreeMap::new();
    let mut terminal_fields = BTreeMap::new();
    let mut terminal_inputs = BTreeMap::new();

    for (name, (body_def, description, params_doc)) in spec.ordinary_flows {
        let producer = format!("ord_{name}");
        let desc_id = format!("{producer}_desc");
        let params_id = format!("{producer}_params");
        let prop_id = format!("{producer}_prop");
        let mut body = serde_json::to_value(body_def).unwrap();
        select_local_sources(&mut body, &dependencies);
        nodes.extend([
            json!({"id": producer, "kind": "builtin.constant", "config": {"type": "flow", "value": body}}),
            json!({"id": desc_id, "kind": "builtin.constant", "config": {"value": description}}),
            json!({"id": params_id, "kind": "builtin.constant", "config": {"value": params_doc}}),
            json!({
                "id": prop_id,
                "kind": "builtin.object",
                "config": {"fields": {"description": "string", "parameters": "object", "interface": "object"}},
                "inputs": {
                    "description": edge(&desc_id, "value"),
                    "parameters": edge(&params_id, "value"),
                    "interface": edge(&producer, "properties")
                }
            }),
        ]);
        flow_fields.insert(name.clone(), "flow");
        flow_inputs.insert(name.clone(), edge(&producer, "value"));
        ordinary_fields.insert(name.clone(), "object");
        ordinary_inputs.insert(name, edge(&prop_id, "value"));
    }

    for (name, (description, input_schema)) in spec.schema_terminals {
        let term_id = format!("term_schema_{name}");
        nodes.push(json!({
            "id": term_id,
            "kind": "builtin.constant",
            "config": {
                "value": {
                    "description": description,
                    "input_schema": input_schema
                }
            }
        }));
        terminal_fields.insert(name.clone(), "object");
        terminal_inputs.insert(name, edge(&term_id, "value"));
    }

    for (name, (body_def, description, params_doc)) in spec.flow_terminals {
        let producer = format!("term_flow_{name}");
        let desc_id = format!("{producer}_desc");
        let params_id = format!("{producer}_params");
        let prop_id = format!("{producer}_prop");
        let mut body = serde_json::to_value(body_def).unwrap();
        select_local_sources(&mut body, &dependencies);
        nodes.extend([
            json!({"id": producer, "kind": "builtin.constant", "config": {"type": "flow", "value": body}}),
            json!({"id": desc_id, "kind": "builtin.constant", "config": {"value": description}}),
            json!({"id": params_id, "kind": "builtin.constant", "config": {"value": params_doc}}),
            json!({
                "id": prop_id,
                "kind": "builtin.object",
                "config": {"fields": {"description": "string", "parameters": "object", "interface": "object"}},
                "inputs": {
                    "description": edge(&desc_id, "value"),
                    "parameters": edge(&params_id, "value"),
                    "interface": edge(&producer, "properties")
                }
            }),
        ]);
        flow_fields.insert(name.clone(), "flow");
        flow_inputs.insert(name.clone(), edge(&producer, "value"));
        terminal_fields.insert(name.clone(), "object");
        terminal_inputs.insert(name, edge(&prop_id, "value"));
    }

    nodes.extend([
        json!({"id": "tools", "kind": "builtin.object", "config": {"fields": flow_fields}, "inputs": flow_inputs}),
        json!({"id": "tool_properties", "kind": "builtin.object", "config": {"fields": ordinary_fields}, "inputs": ordinary_inputs}),
        json!({"id": "terminal_tools", "kind": "builtin.object", "config": {"fields": terminal_fields}, "inputs": terminal_inputs}),
        json!({
            "id": "params",
            "kind": "builtin.parameters",
            "config": {
                "parameters": {
                    "messages": {"type": {"list": "object"}},
                    "model": {"type": "string", "default": "example-model", "secret": false},
                    "base_url": {"type": "string", "default": "https://api.openai.com/v1", "secret": false},
                    "api_key": {"type": "string", "env": "OPENAI_API_KEY"},
                    "timeout_ms": {"type": "uint", "default": 300000, "secret": false},
                    "max_iterations": {"type": "uint", "default": 0, "secret": false},
                    "max_retries": {"type": "uint", "default": 3, "secret": false},
                    "reminder_prompt": {"type": "string", "default": "", "secret": false}
                }
            }
        }),
        json!({
            "id": "agent",
            "kind": "workflow.call",
            "config": {"flow": "terminal-agent"},
            "inputs": {
                "params.messages": edge("params", "messages"),
                "params.terminal_tools": edge("terminal_tools", "value"),
                "params.tools": edge("tools", "value"),
                "params.tool_properties": edge("tool_properties", "value"),
                "params.model": edge("params", "model"),
                "params.base_url": edge("params", "base_url"),
                "params.api_key": edge("params", "api_key"),
                "params.timeout_ms": edge("params", "timeout_ms"),
                "params.max_iterations": edge("params", "max_iterations"),
                "params.max_retries": edge("params", "max_retries"),
                "params.reminder_prompt": edge("params", "reminder_prompt")
            }
        }),
    ]);

    let definition = json!({
        "version": "2026-11-28",
        "dependencies": dependencies,
        "flows": {
            "terminal-agent": {"builtin": "mf-chat.terminal-agent"}
        },
        "nodes": nodes,
        "outputs": [
            {"name": "tool_output", "node": "agent", "port": "tool_output", "optional": true},
            {"name": "tool_call_delta", "node": "agent", "port": "tool_call_delta", "optional": true},
            {"name": "answer", "node": "agent", "port": "answer", "optional": true},
            {"name": "status", "node": "agent", "port": "status"},
            {"name": "terminal_tool", "node": "agent", "port": "terminal_tool", "optional": true},
            {"name": "payload", "node": "agent", "port": "payload", "optional": true},
            {"name": "tool_call", "node": "agent", "port": "tool_call", "optional": true},
            {"name": "text", "node": "agent", "port": "text"},
            {"name": "messages", "node": "agent", "port": "messages"},
            {"name": "usages", "node": "agent", "port": "usages"},
            {"name": "error", "node": "agent", "port": "error", "optional": true},
            {"name": "append", "node": "agent", "port": "append", "optional": true},
            {"name": "replace_context", "node": "agent", "port": "replace_context", "optional": true}
        ]
    });
    WorkflowDefinition::from_json(&definition.to_string()).unwrap()
}

fn run_sync(mut definition: WorkflowDefinition, inputs: Value) -> Value {
    definition.outputs.retain(|output| {
        !matches!(
            output.name.as_ref(),
            "answer" | "tool_call_delta" | "tool_output"
        )
    });
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut context = ExecutionContext::default();
    context.set_workflow_arguments(WorkflowArguments::try_from(inputs).unwrap());
    serde_json::to_value(flow.execute_in_context(&mut context).unwrap()).unwrap()
}

fn run_stream(mut definition: WorkflowDefinition, inputs: Value) -> Vec<Value> {
    definition.execution = Some(Default::default());
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let prepared = instantiate_stream(&plan, &registry).unwrap();
    let instance = FlowRuntime::default()
        .start_stream(
            prepared,
            StreamOptions {
                arguments: WorkflowArguments::try_from(inputs).unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
    let mut outputs = Vec::new();
    while let Some(output) = instance.recv().unwrap() {
        outputs.push(serde_json::to_value(output.outputs).unwrap());
    }
    outputs
}

fn base_inputs(server: &Server, prompt: &str) -> Value {
    json!({
        "params.messages": [{"role": "user", "content": prompt}],
        "params.model": "example-model",
        "params.base_url": server.base_url,
        "params.api_key": "synthetic-key"
    })
}

fn assert_complete_transcript(output: &Value) {
    let messages: Vec<ChatMessage> = serde_json::from_value(output["messages"].clone()).unwrap();
    validate_transcript(&messages, TranscriptMode::Complete).unwrap();
}

#[test]
fn schema_mode_terminal_tool_retries_plain_text_and_invalid_schema_until_valid() {
    let workflow = build_terminal_agent_workflow(TerminalAgentSpec {
        ordinary_flows: BTreeMap::new(),
        schema_terminals: BTreeMap::from([(
            "submit_answer".into(),
            (
                "Submit the final structured JSON answer.".into(),
                json!({
                    "type": "object",
                    "properties": {
                        "answer": {"type": "string", "minLength": 1},
                        "confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0}
                    },
                    "required": ["answer", "confidence"],
                    "additionalProperties": false
                }),
            ),
        )]),
        flow_terminals: BTreeMap::new(),
    });

    let server = Server::start(vec![
        // Turn 1: low-capability model outputs plain text instead of calling the terminal tool.
        Reply::text("{\"answer\": \"42\"}"),
        // Turn 2: model calls terminal tool with invalid arguments (empty answer, confidence > 1, extra field).
        tool_reply(
            json!([call(
                "call_bad",
                "submit_answer",
                json!({"answer": "", "confidence": 1.5, "extra": true})
            )]),
            false,
        ),
        // Turn 3: model self-corrects and supplies a valid payload.
        tool_reply(
            json!([call(
                "call_ok",
                "submit_answer",
                json!({"answer": "42", "confidence": 0.9})
            )]),
            false,
        ),
    ]);

    let output = run_sync(workflow, base_inputs(&server, "What is the answer?"));
    assert_eq!(output["status"], json!("succeeded"));
    assert_eq!(output["terminal_tool"], json!("submit_answer"));
    assert_eq!(
        output["payload"],
        json!({"answer": "42", "confidence": 0.9})
    );
    assert_eq!(output["tool_call"]["id"], json!("call_ok"));
    assert_eq!(output["tool_call"]["name"], json!("submit_answer"));
    assert_complete_transcript(&output);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    // Request 2 carries the built-in reminder naming `submit_answer`.
    let req2_msgs = requests[1].body["messages"].as_array().unwrap();
    assert_eq!(req2_msgs.last().unwrap()["role"], json!("user"));
    assert!(
        req2_msgs.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("submit_answer")
    );
    // Request 3 carries the JSON Schema validation error in the tool result.
    let req3_msgs = requests[2].body["messages"].as_array().unwrap();
    let tool_err = req3_msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(tool_err.contains("/answer"), "{tool_err}");
    assert!(tool_err.contains("/confidence"), "{tool_err}");
    assert!(tool_err.contains("extra"), "{tool_err}");
}

#[test]
fn multiple_terminal_tools_mix_schema_and_flow_modes_with_ordinary_tool_schema_validation() {
    let make_workflow = || {
        build_terminal_agent_workflow(TerminalAgentSpec {
            ordinary_flows: BTreeMap::from([(
                "calculator".into(),
                (
                    calculator_body(),
                    "Perform arithmetic on two numbers.".into(),
                    json!({
                        "operation": {
                            "description": "Arithmetic operation",
                            "enum": ["add", "subtract", "multiply", "divide"]
                        },
                        "left": {"description": "Left operand"},
                        "right": {"description": "Right operand"}
                    }),
                ),
            )]),
            schema_terminals: BTreeMap::from([(
                "submit_answer".into(),
                (
                    "Submit the computed numeric answer.".into(),
                    json!({
                        "type": "object",
                        "properties": {"value": {"type": "number"}},
                        "required": ["value"],
                        "additionalProperties": false
                    }),
                ),
            )]),
            flow_terminals: BTreeMap::from([(
                "escalate".into(),
                (
                    escalate_flow_body(),
                    "Escalate to a human reviewer with an INC- ticket reference.".into(),
                    json!({
                        "reason": {"description": "Escalation reason", "minLength": 5}
                    }),
                ),
            )]),
        })
    };

    // Run 1: ordinary tool JSON Schema validation rejects invalid enum before execution,
    // then valid ordinary tool runs, then Schema-mode terminal tool terminates.
    let server_schema = Server::start(vec![
        tool_reply(
            json!([call(
                "calc_bad",
                "calculator",
                json!({"operation": "pow", "left": 2, "right": 3})
            )]),
            false,
        ),
        tool_reply(
            json!([call(
                "calc_ok",
                "calculator",
                json!({"operation": "add", "left": 20, "right": 22})
            )]),
            false,
        ),
        tool_reply(
            json!([call("done_1", "submit_answer", json!({"value": 42}))]),
            false,
        ),
    ]);
    let out1 = run_sync(
        make_workflow(),
        base_inputs(&server_schema, "Compute 20 + 22"),
    );
    assert_eq!(out1["status"], json!("succeeded"));
    assert_eq!(out1["terminal_tool"], json!("submit_answer"));
    assert_eq!(out1["payload"], json!({"value": 42}));
    assert_complete_transcript(&out1);
    let reqs1 = server_schema.requests();
    assert_eq!(reqs1.len(), 3);
    // Verify all 3 tools (ordinary + 2 terminal tools) were advertised to the model.
    assert_eq!(reqs1[0].body["tools"].as_array().unwrap().len(), 3);
    // Verify ordinary tool schema error caught `"pow"` before invoking calculator.
    let bad_calc_result = reqs1[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(bad_calc_result.contains("/operation"), "{bad_calc_result}");
    assert!(bad_calc_result.contains("add"), "{bad_calc_result}");

    // Run 2: Flow-mode terminal tool rejects first on JSON Schema (`minLength: 5`),
    // then rejects on Flow business rule (`INC-` required), then accepts and returns Flow outputs.
    let server_flow = Server::start(vec![
        tool_reply(
            json!([call("esc_1", "escalate", json!({"reason": "no"}))]),
            false,
        ),
        tool_reply(
            json!([call(
                "esc_2",
                "escalate",
                json!({"reason": "needs manual approval"})
            )]),
            false,
        ),
        tool_reply(
            json!([call(
                "esc_3",
                "escalate",
                json!({"reason": "blocked by INC-404"})
            )]),
            false,
        ),
    ]);
    let out2 = run_sync(
        make_workflow(),
        base_inputs(&server_flow, "Handle incident"),
    );
    assert_eq!(out2["status"], json!("succeeded"));
    assert_eq!(out2["terminal_tool"], json!("escalate"));
    assert_eq!(
        out2["payload"],
        json!({"escalated": true, "reason": "blocked by INC-404"})
    );
    assert_eq!(out2["tool_call"]["id"], json!("esc_3"));
    assert_complete_transcript(&out2);
    let reqs2 = server_flow.requests();
    assert_eq!(reqs2.len(), 3);
    let schema_err = reqs2[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(schema_err.contains("/reason"), "{schema_err}");
    assert!(schema_err.contains("shorter than 5"), "{schema_err}");
    let flow_err = reqs2[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(flow_err.contains("INC-"), "{flow_err}");
}

#[test]
fn mixed_ordinary_and_terminal_calls_and_multiple_terminal_calls_recover() {
    let workflow = build_terminal_agent_workflow(TerminalAgentSpec {
        ordinary_flows: BTreeMap::from([(
            "calculator".into(),
            (calculator_body(), "Perform arithmetic.".into(), json!({})),
        )]),
        schema_terminals: BTreeMap::from([
            (
                "submit_answer".into(),
                (
                    "Submit final answer.".into(),
                    json!({
                        "type": "object",
                        "properties": {"answer": {"type": "string"}},
                        "required": ["answer"],
                        "additionalProperties": false
                    }),
                ),
            ),
            (
                "abort_task".into(),
                (
                    "Abort with a reason.".into(),
                    json!({
                        "type": "object",
                        "properties": {"reason": {"type": "string"}},
                        "required": ["reason"],
                        "additionalProperties": false
                    }),
                ),
            ),
        ]),
        flow_terminals: BTreeMap::new(),
    });

    let server = Server::start(vec![
        // Turn 1: mixed ordinary + terminal tool in the same turn.
        tool_reply(
            json!([
                call(
                    "c1",
                    "calculator",
                    json!({"operation": "add", "left": 2, "right": 3})
                ),
                call("t1", "submit_answer", json!({"answer": "guess"}))
            ]),
            false,
        ),
        // Turn 2: two terminal tools in the same turn.
        tool_reply(
            json!([
                call("t2", "submit_answer", json!({"answer": "5"})),
                call("t3", "abort_task", json!({"reason": "unsure"}))
            ]),
            false,
        ),
        // Turn 3: single valid terminal tool call.
        tool_reply(
            json!([call("t4", "submit_answer", json!({"answer": "5.0"}))]),
            false,
        ),
    ]);

    let output = run_sync(workflow, base_inputs(&server, "Add 2 and 3"));
    assert_eq!(output["status"], json!("succeeded"));
    assert_eq!(output["terminal_tool"], json!("submit_answer"));
    assert_eq!(output["payload"], json!({"answer": "5.0"}));
    assert_complete_transcript(&output);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    // After turn 1, ordinary tool `c1` succeeded (`5.0`) while terminal call `t1` got an error.
    let req2_msgs = reqs[1].body["messages"].as_array().unwrap();
    let r_c1 = req2_msgs
        .iter()
        .find(|m| m["tool_call_id"] == json!("c1"))
        .unwrap();
    let r_t1 = req2_msgs
        .iter()
        .find(|m| m["tool_call_id"] == json!("t1"))
        .unwrap();
    assert_eq!(r_c1["content"], json!("5.0"));
    assert!(
        r_t1["content"]
            .as_str()
            .unwrap()
            .contains("together with other tools")
    );
    // After turn 2, both terminal calls received error tool results.
    let req3_msgs = reqs[2].body["messages"].as_array().unwrap();
    for id in ["t2", "t3"] {
        let msg = req3_msgs
            .iter()
            .find(|m| m["tool_call_id"] == json!(id))
            .unwrap();
        assert!(
            msg["content"]
                .as_str()
                .unwrap()
                .contains("exactly one terminal tool")
        );
    }
}

#[test]
fn retry_and_iteration_budgets_fail_cleanly_without_publishing_payload() {
    let make_workflow = || {
        build_terminal_agent_workflow(TerminalAgentSpec {
            ordinary_flows: BTreeMap::from([(
                "calculator".into(),
                (calculator_body(), "Calculate.".into(), json!({})),
            )]),
            schema_terminals: BTreeMap::from([(
                "submit_answer".into(),
                (
                    "Submit answer.".into(),
                    json!({
                        "type": "object",
                        "properties": {"n": {"type": "integer"}},
                        "required": ["n"],
                        "additionalProperties": false
                    }),
                ),
            )]),
            flow_terminals: BTreeMap::new(),
        })
    };

    // Case 1: max_retries = 1 exhausted with custom reminder_prompt.
    let server_retry = Server::start(vec![
        Reply::text("plain text 1"),
        tool_reply(
            json!([call("bad", "submit_answer", json!({"n": "not-an-int"}))]),
            false,
        ),
    ]);
    let mut inputs_retry = base_inputs(&server_retry, "Return an integer");
    inputs_retry["params.max_retries"] = json!(1);
    inputs_retry["params.reminder_prompt"] = json!("CUSTOM REMINDER: call submit_answer!");
    let out_retry = run_sync(make_workflow(), inputs_retry);
    assert_eq!(out_retry["status"], json!("failed"));
    assert!(out_retry.get("payload").is_none());
    assert!(out_retry.get("terminal_tool").is_none());
    assert!(out_retry.get("tool_call").is_none());
    assert!(
        out_retry["error"]
            .as_str()
            .unwrap()
            .contains("retries exhausted")
    );
    assert_complete_transcript(&out_retry);
    let req2 = server_retry.requests()[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(req2, "CUSTOM REMINDER: call submit_answer!");

    // Case 2: max_iterations = 2 exhausted by ordinary tool calls.
    let server_iter = Server::start(vec![
        tool_reply(
            json!([call(
                "c1",
                "calculator",
                json!({"operation": "add", "left": 1, "right": 1})
            )]),
            false,
        ),
        tool_reply(
            json!([call(
                "c2",
                "calculator",
                json!({"operation": "add", "left": 2, "right": 2})
            )]),
            false,
        ),
    ]);
    let mut inputs_iter = base_inputs(&server_iter, "Keep calculating");
    inputs_iter["params.max_iterations"] = json!(2);
    let out_iter = run_sync(make_workflow(), inputs_iter);
    assert_eq!(out_iter["status"], json!("failed"));
    assert!(out_iter.get("payload").is_none());
    assert!(
        out_iter["error"]
            .as_str()
            .unwrap()
            .contains("maximum iterations")
    );
    assert_eq!(server_iter.requests().len(), 2);
    assert_complete_transcript(&out_iter);
}

#[test]
fn streaming_execution_forwards_deltas_and_publishes_terminal_payload() {
    let workflow = build_terminal_agent_workflow(TerminalAgentSpec {
        ordinary_flows: BTreeMap::new(),
        schema_terminals: BTreeMap::from([(
            "submit_answer".into(),
            (
                "Submit structured answer.".into(),
                json!({
                    "type": "object",
                    "properties": {"ok": {"type": "boolean"}},
                    "required": ["ok"],
                    "additionalProperties": false
                }),
            ),
        )]),
        flow_terminals: BTreeMap::new(),
    });

    let server = Server::start(vec![
        Reply::stream_text("Let me think first."),
        tool_reply(
            json!([call("done", "submit_answer", json!({"ok": true}))]),
            true,
        ),
    ]);

    let emissions = run_stream(workflow, base_inputs(&server, "Stream check"));
    assert!(
        emissions.iter().any(|item| item.get("answer").is_some()),
        "expected streamed answer deltas: {emissions:?}"
    );
    assert!(
        emissions
            .iter()
            .any(|item| item.get("tool_call_delta").is_some()),
        "expected streamed tool_call_delta: {emissions:?}"
    );
    let final_output = emissions
        .iter()
        .find(|item| item.get("status").is_some())
        .expect("terminal output");
    assert_eq!(final_output["status"], json!("succeeded"));
    assert_eq!(final_output["terminal_tool"], json!("submit_answer"));
    assert_eq!(final_output["payload"], json!({"ok": true}));
}

#[test]
fn ordinary_mf_chat_agent_validates_tool_arguments_with_json_schema_by_default() {
    let parameters = BTreeMap::from([(
        "operation".into(),
        serde_json::from_value(json!({"description": "Arithmetic operation"})).unwrap(),
    )]);
    let mut workflow = tool_values::configured_agent(BTreeMap::from([(
        "calculator".into(),
        FlowTool {
            description: "Calculate.".into(),
            parameters,
            body: calculator_body(),
        },
    )]));
    // Attach an `enum` JSON Schema constraint to `operation` in the ordinary tool properties.
    let params_node = workflow
        .nodes
        .iter_mut()
        .find(|node| node.id.as_str() == "tool_calculator_parameters")
        .unwrap();
    params_node.config["value"] = json!({
        "operation": {
            "description": "Arithmetic operation",
            "enum": ["add", "subtract", "multiply", "divide"]
        },
        "left": {"description": "First operand", "minimum": 0},
        "right": {"description": "Second operand"}
    });

    let server = Server::start(vec![
        tool_reply(
            json!([
                call(
                    "bad_enum",
                    "calculator",
                    json!({"operation": "mod", "left": 5, "right": 2})
                ),
                call(
                    "bad_min",
                    "calculator",
                    json!({"operation": "add", "left": -3, "right": 2})
                ),
                call(
                    "ok",
                    "calculator",
                    json!({"operation": "add", "left": 3, "right": 2})
                )
            ]),
            false,
        ),
        Reply::text("Done: 5"),
    ]);

    let output = run_sync(workflow, base_inputs(&server, "Compute"));
    assert_eq!(output["status"], json!("succeeded"));
    assert_eq!(output["text"], json!("Done: 5"));
    let reqs = server.requests();
    let req2_msgs = reqs[1].body["messages"].as_array().unwrap();
    let bad_enum = req2_msgs
        .iter()
        .find(|m| m["tool_call_id"] == json!("bad_enum"))
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let bad_min = req2_msgs
        .iter()
        .find(|m| m["tool_call_id"] == json!("bad_min"))
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let ok = req2_msgs
        .iter()
        .find(|m| m["tool_call_id"] == json!("ok"))
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(bad_enum.contains("/operation"), "{bad_enum}");
    assert!(bad_min.contains("/left"), "{bad_min}");
    assert!(bad_min.contains("minimum"), "{bad_min}");
    assert_eq!(ok, "5.0");
}

#[test]
fn terminal_agent_structured_example_resolves_compiles_and_executes() {
    let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/terminal-agent-structured.json");
    let definition =
        WorkflowDefinition::from_json(&std::fs::read_to_string(&example_path).unwrap()).unwrap();
    let resolved =
        mf_compiler::resolve_flows(&definition, Some(example_path.parent().unwrap())).unwrap();
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = mf_compiler::plan_resolved_workflow(&resolved).unwrap();
    let prepared = instantiate_stream(&plan, &registry).unwrap();

    let server = Server::start(vec![
        tool_reply(
            json!([call(
                "c1",
                "calculator",
                json!({"operation": "multiply", "left": 6, "right": 7})
            )]),
            true,
        ),
        tool_reply(
            json!([call(
                "done",
                "submit_answer",
                json!({"result": 42, "explanation": "6 * 7 = 42"})
            )]),
            true,
        ),
    ]);
    let instance = FlowRuntime::default()
        .start_stream(
            prepared,
            StreamOptions {
                arguments: WorkflowArguments::try_from(base_inputs(&server, "Multiply 6 by 7"))
                    .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
    let mut deltas = Vec::new();
    let mut terminal = None;
    while let Some(emission) = instance.recv().unwrap() {
        if let Some(delta) = emission.outputs.get("tool_call_delta") {
            deltas.push(serde_json::to_value(delta).unwrap());
        }
        if emission.outputs.contains_key("append") {
            terminal = Some(emission.outputs);
        }
    }
    assert!(
        !deltas.is_empty(),
        "expected streamed tool_call_delta previews"
    );
    let raw = terminal.expect("expected terminal append output");
    let output = serde_json::to_value(&raw).unwrap();
    assert_eq!(output["status"], json!("succeeded"));
    assert_eq!(output["terminal_tool"], json!("submit_answer"));
    assert_eq!(
        output["payload"],
        json!({"result": 42, "explanation": "6 * 7 = 42"})
    );
    let decoded = mf_chat::ConversationResult::decode(raw).unwrap();
    assert_eq!(decoded.status, "succeeded");
    assert_eq!(
        decoded.final_text(),
        Some("{\"explanation\":\"6 * 7 = 42\",\"result\":42}")
    );
}

#[test]
fn malformed_json_terminal_tool_arguments_recover_and_native_parameter_schema_validates() {
    let native_schema_flow = WorkflowDefinition::from_json(
        &json!({
            "version": "2026-11-28",
            "dependencies": {},
            "nodes": [{
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "ticket": {
                            "type": "string",
                            "secret": false,
                            "description": "Incident ticket identifier",
                            "schema": {"pattern": "^INC-[0-9]+$"}
                        }
                    }
                }
            }],
            "outputs": [
                {"name": "ticket", "node": "params", "port": "ticket"}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let workflow = build_terminal_agent_workflow(TerminalAgentSpec {
        ordinary_flows: BTreeMap::new(),
        schema_terminals: BTreeMap::new(),
        flow_terminals: BTreeMap::from([(
            "submit_ticket".into(),
            (
                native_schema_flow,
                "Submit an incident ticket ID.".into(),
                json!({}),
            ),
        )]),
    });

    let server = Server::start(vec![
        // Turn 1: syntactically broken JSON arguments surfaced by builtin.llm.
        tool_reply(
            json!([{"id": "bad_json", "type": "function", "function": {"name": "submit_ticket", "arguments": "{\"ticket\":"}}]),
            false,
        ),
        // Turn 2: valid JSON object, but violates native `builtin.parameters` regex schema.
        tool_reply(
            json!([call(
                "bad_pattern",
                "submit_ticket",
                json!({"ticket": "WRONG"})
            )]),
            false,
        ),
        // Turn 3: valid payload matching native parameter schema.
        tool_reply(
            json!([call(
                "good_ticket",
                "submit_ticket",
                json!({"ticket": "INC-9001"})
            )]),
            false,
        ),
    ]);

    let output = run_sync(workflow, base_inputs(&server, "File incident 9001"));
    assert_eq!(output["status"], json!("succeeded"));
    assert_eq!(output["terminal_tool"], json!("submit_ticket"));
    assert_eq!(output["payload"], json!({"ticket": "INC-9001"}));
    assert_complete_transcript(&output);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    // Native `builtin.parameters` description & schema projected into advertised tool definition.
    let advertised = &reqs[0].body["tools"][0]["function"]["parameters"]["properties"]["ticket"];
    assert_eq!(
        advertised["description"],
        json!("Incident ticket identifier")
    );
    assert_eq!(advertised["pattern"], json!("^INC-[0-9]+$"));
    // Turn 1 error fed back as tool result.
    let err1 = reqs[1].body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(err1.contains("arguments must be a JSON object"), "{err1}");
    // Turn 2 error caught by JSON Schema pattern constraint.
    let err2 = reqs[2].body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(err2.contains("pattern") || err2.contains("INC-"), "{err2}");
}

#[test]
fn consecutive_retries_reset_after_successful_ordinary_tool_call_and_bound_stuck_loops() {
    let make_workflow = || {
        build_terminal_agent_workflow(TerminalAgentSpec {
            ordinary_flows: BTreeMap::from([(
                "calculator".into(),
                (calculator_body(), "Calculate.".into(), json!({})),
            )]),
            schema_terminals: BTreeMap::from([(
                "submit_answer".into(),
                (
                    "Submit integer answer.".into(),
                    json!({
                        "type": "object",
                        "properties": {"n": {"type": "integer"}},
                        "required": ["n"],
                        "additionalProperties": false
                    }),
                ),
            )]),
            flow_terminals: BTreeMap::new(),
        })
    };

    // With max_retries = 1 and unlimited max_iterations (default 0):
    // Turn 1: plain text (retries: 0 -> 1)
    // Turn 2: valid ordinary tool succeeds (resets retries: 1 -> 0!)
    // Turn 3: invalid terminal tool (retries: 0 -> 1, allowed because Turn 2 reset retries!)
    // Turn 4: valid terminal tool -> succeeds!
    let server_reset = Server::start(vec![
        Reply::text("thinking out loud"),
        tool_reply(
            json!([call(
                "c1",
                "calculator",
                json!({"operation": "add", "left": 20, "right": 22})
            )]),
            false,
        ),
        tool_reply(
            json!([call("t_bad", "submit_answer", json!({"n": "bad"}))]),
            false,
        ),
        tool_reply(
            json!([call("t_ok", "submit_answer", json!({"n": 42}))]),
            false,
        ),
    ]);
    let mut inputs_reset = base_inputs(&server_reset, "Add 20 and 22");
    inputs_reset["params.max_retries"] = json!(1);
    let out_reset = run_sync(make_workflow(), inputs_reset);
    assert_eq!(out_reset["status"], json!("succeeded"), "{out_reset}");
    assert_eq!(out_reset["terminal_tool"], json!("submit_answer"));
    assert_eq!(out_reset["payload"], json!({"n": 42}));
    assert_eq!(server_reset.requests().len(), 4);

    // Consecutive all-failed ordinary tool turns do NOT reset retries and fail fast
    // even when max_iterations is 0 (unlimited).
    let server_stuck = Server::start(vec![
        tool_reply(json!([call("u1", "unknown_tool", json!({}))]), false),
        tool_reply(json!([call("u2", "unknown_tool", json!({}))]), false),
    ]);
    let mut inputs_stuck = base_inputs(&server_stuck, "Call a tool");
    inputs_stuck["params.max_retries"] = json!(1);
    let out_stuck = run_sync(make_workflow(), inputs_stuck);
    assert_eq!(out_stuck["status"], json!("failed"), "{out_stuck}");
    assert!(
        out_stuck["error"]
            .as_str()
            .unwrap()
            .contains("retries exhausted")
    );
    assert_eq!(server_stuck.requests().len(), 2);
}
