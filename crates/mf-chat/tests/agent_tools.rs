#![cfg(unix)]

#[path = "common/snapshots.rs"]
mod snapshots;
#[path = "common/tool_values.rs"]
mod tool_values;

extern crate mfn_code as _;
extern crate mfn_core as _;

use mf_chat::flows::agent::{agent_definition, agent_turn_definition};
use mf_compiler::{
    NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled, instantiate_stream,
    resolve_flows,
};
use mf_runtime::{
    CompiledGraph, ExecutionContext, FlowRuntime, NodeSnapshot, SnapshotEvent, SnapshotOutcome,
    StreamOptions, WorkflowArguments,
};
use mfn_llm::test_support::{Reply, Server, messages};
use serde_json::{Value, json};
use snapshots::record_snapshots;
use std::collections::BTreeMap;
use tool_values::{FlowTool, configured_agent, local_dependencies, select_local_sources};

fn calculator_tools() -> BTreeMap<String, FlowTool> {
    let body = WorkflowDefinition::from_json(include_str!(
        "../../../examples/agent-calculator/calculator.json"
    ))
    .unwrap();
    let parameters = serde_json::from_value(json!({
        "operation":{"description":"The arithmetic operation."},
        "left":{"description":"First operand."},
        "right":{"description":"Second operand."}
    }))
    .unwrap();
    BTreeMap::from([(
        "calculator".into(),
        FlowTool {
            description: "Calculate with two numbers.".into(),
            parameters,
            body,
        },
    )])
}

fn inputs(server: &Server) -> Value {
    json!({
        "params.messages":[{"role":"user","content":"Calculate two plus three and three times four."}],
        "params.model":"example-model",
        "params.base_url":server.base_url,
        "params.api_key":"synthetic-agent-key"
    })
}

fn arguments(inputs: Value) -> WorkflowArguments {
    WorkflowArguments::try_from(inputs).unwrap()
}

fn memory(definition: WorkflowDefinition, inputs: Value) -> (Value, Vec<SnapshotEvent>) {
    memory_with_portals(definition, inputs, Default::default())
}

fn memory_with_portals(
    mut definition: WorkflowDefinition,
    inputs: Value,
    portals: mf_runtime::NodeValues,
) -> (Value, Vec<SnapshotEvent>) {
    // The same definition exposes a streaming answer. A synchronous consumer
    // deliberately subscribes only to its terminal outputs.
    definition.outputs.retain(|output| output.name != "answer");
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut context = ExecutionContext::default();
    let events = record_snapshots(&mut context);
    context.set_workflow_arguments(arguments(inputs));
    context.set_portals(portals);
    let output = flow.execute_in_context(&mut context).unwrap();
    (
        serde_json::to_value(output).unwrap(),
        events.try_iter().collect(),
    )
}

fn finite_stream(mut definition: WorkflowDefinition, inputs: Value) -> Vec<Value> {
    definition.execution = Some(Default::default());
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let prepared = instantiate_stream(&plan, &registry).unwrap();
    let instance = FlowRuntime::default()
        .start_stream(
            prepared,
            StreamOptions {
                arguments: arguments(inputs),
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

fn terminal(outputs: &[Value]) -> &Value {
    let terminals = outputs
        .iter()
        .filter(|output| output.get("status").is_some())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1, "{outputs:?}");
    terminals[0]
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"id":id, "type":"function", "function":{
        "name":name, "arguments":arguments.to_string()
    }})
}

fn tool_reply(calls: Value, stream: bool) -> Reply {
    tool_reply_with_usage(calls, stream, 2)
}

fn tool_reply_with_usage(calls: Value, stream: bool, prompt_tokens: u64) -> Reply {
    let usage = json!({"prompt_tokens":prompt_tokens, "completion_tokens":1, "total_tokens":prompt_tokens + 1});
    if stream {
        let mut indexed = calls;
        for (index, call) in indexed.as_array_mut().unwrap().iter_mut().enumerate() {
            call["index"] = json!(index);
        }
        let chunk = json!({"id":"agent-tools", "object":"chat.completion.chunk", "created":0,
            "model":"example-model", "choices":[{"index":0, "delta":{"tool_calls":indexed}, "finish_reason":null}]});
        let finish = json!({"id":"agent-tools", "object":"chat.completion.chunk", "created":0,
            "model":"example-model", "choices":[{"index":0, "delta":{}, "finish_reason":"tool_calls"}],
            "usage":usage});
        let mut reply = Reply::stream_text("");
        reply.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        reply
    } else {
        Reply::json(
            json!({"id":"agent-tools", "object":"chat.completion", "created":0,
            "model":"example-model", "choices":[{"index":0,
                "message":{"role":"assistant", "content":null, "tool_calls":calls},
                "finish_reason":"tool_calls"}],
            "usage":usage}),
        )
    }
}

fn assert_success(output: &Value, text: &str, calls: usize) {
    assert_eq!(output["status"], "succeeded", "{output}");
    assert_eq!(output["text"], text);
    assert!(output.get("error").is_none_or(|error| error == ""));
    let generated = <Vec<mfn_llm::ChatMessage> as mf_runtime::InputValue>::decode(
        output["messages"].clone().into(),
    )
    .unwrap();
    mfn_llm::validate_transcript(&generated, mfn_llm::TranscriptMode::Complete).unwrap();
    assert!(generated.iter().all(|message| matches!(
        message,
        mfn_llm::ChatMessage::Assistant { .. } | mfn_llm::ChatMessage::ToolResult { .. }
    )));
    assert_eq!(
        output["messages"].as_array().unwrap().last().unwrap()["content"],
        text
    );
    let usages = output["usages"].as_array().unwrap();
    assert_eq!(usages.len(), calls);
    for usage in usages {
        assert_eq!(usage["node"]["kind"], "builtin.llm");
        assert_eq!(
            usage["usage"],
            json!({"input_tokens":2,"output_tokens":1,"total_tokens":3})
        );
    }
}

fn assert_calculator_schema(tools: &Value) {
    assert_eq!(
        tools,
        &json!([{"type":"function", "function":{
            "name":"calculator", "description":"Calculate with two numbers.",
            "parameters":{
                "type":"object", "properties":{
                    "left":{"type":"number", "description":"First operand."},
                    "operation":{"type":"string", "description":"The arithmetic operation."},
                    "right":{"type":"number", "description":"Second operand."}
                },
                "required":["left","operation","right"], "additionalProperties":false
            }
        }}])
    );
}

fn root_agent_snapshot(history: &[SnapshotEvent]) -> &NodeSnapshot {
    &history
        .iter()
        .rfind(|entry| entry.scope.is_empty() && entry.node.as_ref() == "agent")
        .unwrap()
        .snapshot
}

fn assert_catalog_once_outside_loop(history: &[SnapshotEvent], tool_count: usize) {
    let started = history
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.snapshot.outcome == SnapshotOutcome::Started)
        .collect::<Vec<_>>();
    let catalogs = started
        .iter()
        .filter(|(_, entry)| {
            entry.node.as_ref() == "catalog"
                && entry
                    .scope
                    .iter()
                    .map(|scope| scope.node_id())
                    .eq(["agent"])
        })
        .collect::<Vec<_>>();
    assert_eq!(catalogs.len(), 1);
    let (repeat_index, repeat) = started
        .iter()
        .find(|(_, entry)| entry.node.as_ref() == "repeat")
        .unwrap();
    assert!(catalogs[0].0 < *repeat_index);
    let projections = started
        .iter()
        .filter(|(_, entry)| entry.node.as_ref() == "definition")
        .collect::<Vec<_>>();
    assert_eq!(projections.len(), tool_count);
    for (index, projection) in projections {
        assert!(*index < *repeat_index);
        assert!(
            projection
                .scope
                .iter()
                .any(|scope| scope.node_id() == "catalog")
        );
        assert!(
            projection
                .scope
                .iter()
                .all(|scope| scope.node_id() != "repeat")
        );
    }
    // Runtime capabilities stay native through the caller map and Loop state;
    // snapshots expose neither executable bodies nor the chat credential.
    let snapshot = &repeat.snapshot;
    let tools = snapshot.inputs.get("tools").unwrap().as_object().unwrap();
    assert_eq!(tools.len(), tool_count);
    // Each capability stays a native Flow; the callable properties travel beside it.
    assert!(tools.values().all(|tool| tool.as_str() == Some("<Flow>")));
    let properties = snapshot
        .inputs
        .get("tool_properties")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(properties.len(), tool_count);
    for property in properties.values() {
        let record = property.as_object().unwrap();
        assert_eq!(record.len(), 3);
        assert!(
            record["description"]
                .as_str()
                .is_some_and(|description| !description.is_empty() && description != "[REDACTED]")
        );
        assert!(record["parameters"].is_object());
        assert_eq!(record["interface"]["callable"].as_bool(), Some(true));
    }
    for entry in history {
        let serialized = serde_json::to_string(&entry.snapshot).unwrap();
        assert!(
            !serialized.contains("synthetic-agent-key"),
            "{}: {serialized}",
            entry.node
        );
        assert!(
            !serialized.contains("flow_0"),
            "{}: {serialized}",
            entry.node
        );
    }
}

// Compare authored/lowered definitions recursively, not observation descriptions:
// runtime origins legitimately include the caller's differing root workflow ID.
fn author_graph(graph: &CompiledGraph) -> Value {
    let children = graph
        .children
        .iter()
        .map(|(owner, bindings)| {
            let bindings = bindings
                .iter()
                .map(|(binding, child)| (binding.clone(), author_graph(child)))
                .collect::<BTreeMap<_, _>>();
            (owner.as_str(), bindings)
        })
        .collect::<BTreeMap<_, _>>();
    json!({"definition":graph.definition,"children":children})
}

#[test]
fn zero_one_and_three_tool_supersets_keep_the_same_agent_source_and_ports() {
    let source = agent_definition().unwrap();
    let value = serde_json::to_value(&source).unwrap();
    let node = |id: &str| {
        value["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == id)
            .unwrap()
    };
    let parameters = node("params")["config"]["parameters"].as_object().unwrap();
    assert_eq!(parameters.len(), 12);
    assert_eq!(parameters["timeout_ms"]["default"], json!(300000));
    assert_eq!(parameters["dynamic_tools"]["default"], json!([]));
    assert_eq!(parameters["dynamic_tool_routes"]["default"], json!({}));
    assert!(!parameters.contains_key("context"));
    assert_eq!(parameters["tools"]["type"], json!({"map":"flow"}));
    assert_eq!(
        parameters["tool_properties"]["type"],
        json!({"map":"object"})
    );
    assert!(parameters["tools"].get("default").is_none());
    assert!(parameters.get("descriptions").is_none());
    assert!(!value.to_string().contains("flow_0"));
    assert_eq!(node("catalog")["kind"], "workflow.call");
    let catalog_flow = node("catalog")["config"]["flow"].as_str().unwrap();
    assert_eq!(
        value["flows"][catalog_flow]["builtin"],
        "mf-chat.tool-catalog"
    );
    let repeat = node("repeat");
    let shared_inputs = repeat["config"]["inputs"].as_object().unwrap();
    assert_eq!(shared_inputs.len(), 12);
    assert_eq!(shared_inputs["timeout_ms"], json!("uint"));
    assert_eq!(
        shared_inputs["dynamic_tool_routes"],
        json!({"map":"object"})
    );
    assert!(!shared_inputs.contains_key("context"));
    assert_eq!(
        repeat["inputs"]["working_messages"],
        json!({"$ref":"params.messages"})
    );
    assert_eq!(shared_inputs["tools"], json!({"map":"flow"}));
    assert_eq!(shared_inputs["tool_properties"], json!({"map":"object"}));
    assert_eq!(shared_inputs["tool_definitions"], json!({"list":"object"}));
    let variables = repeat["config"]["variables"].as_array().unwrap();
    assert_eq!(
        variables
            .iter()
            .map(|variable| &variable["name"])
            .collect::<Vec<_>>(),
        [
            &json!("working_messages"),
            &json!("generated"),
            &json!("checkpointed"),
            &json!("usages"),
            &json!("text"),
            &json!("outcome"),
            &json!("error")
        ]
    );
    assert!(variables.iter().all(|variable| variable["type"] != "flow"));
    let body = &repeat["config"]["body"];
    assert_eq!(body["outputs"].as_array().unwrap().len(), variables.len());
    assert!(
        body["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|node| { node["kind"] != mf_runtime::ASSIGN_KIND })
    );
    let turn = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "turn")
        .unwrap();
    assert_eq!(
        turn["inputs"]["params.timeout_ms"],
        json!({"$ref":"%loop.timeout_ms"})
    );
    let agent_turn = serde_json::to_value(agent_turn_definition().unwrap()).unwrap();
    let turn_params = agent_turn["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "params")
        .unwrap();
    assert_eq!(
        turn_params["config"]["parameters"]["timeout_ms"]["default"],
        json!(300000)
    );
    let turn_model = agent_turn["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "model")
        .unwrap();
    assert_eq!(
        turn_model["config"]["timeout_ms"],
        json!({"$ref":"params.timeout_ms"})
    );
    let dispatch = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "dispatch")
        .unwrap();
    let dispatch_flow = dispatch["config"]["flow"].as_str().unwrap();
    assert_eq!(body["flows"][dispatch_flow]["builtin"], "mf-chat.tool-uses");
    assert_eq!(
        dispatch["inputs"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "params.calls",
            "params.dynamic_tool_routes",
            "params.model_call_id",
            "params.tool_properties",
            "params.tools"
        ]
    );
    assert_eq!(
        dispatch["inputs"]["params.model_call_id"],
        json!({"$ref":"reply.model_call_id"})
    );
    assert!(dispatch["config"].get("body").is_none());

    let registry = NodeRegistry::from_inventory().unwrap();
    let calculator = calculator_tools().remove("calculator").unwrap();
    let mut compiled_baseline = None;
    let mut caller_baseline = None;
    for names in [
        vec![],
        vec!["calculator"],
        vec!["add", "multiply", "subtract"],
    ] {
        let tools = names
            .iter()
            .map(|name| ((*name).to_owned(), calculator.clone()))
            .collect();
        let definition = configured_agent(tools);
        let caller = definition
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "agent")
            .unwrap();
        if let Some(baseline) = &caller_baseline {
            assert_eq!(caller, baseline);
        } else {
            caller_baseline = Some(caller.clone());
        }
        let resolved = resolve_flows(&definition, None).unwrap();
        let resolved_child = &resolved.children[&"agent".into()]["body"];
        let router = &resolved_child.children[&"repeat".into()]["body"].children
            [&"dispatch".into()]["body"]
            .children[&"dispatch".into()]["body"];
        assert_eq!(
            router
                .children
                .get(&"execute".into())
                .map_or(0, BTreeMap::len),
            names.len()
        );
        assert_eq!(
            router
                .definition
                .nodes
                .iter()
                .find(|node| node.id.as_str() == "execute")
                .unwrap()
                .config["routes"],
            json!(names)
        );
        let plan = compile_definition(&definition, &registry).unwrap();
        let child = &plan.graph.children[&"agent".into()]["body"];
        let shape = author_graph(&tool_values::without_specialized_routes(child));
        if let Some(baseline) = &compiled_baseline {
            assert_eq!(&shape, baseline);
        } else {
            compiled_baseline = Some(shape);
        }
        assert_eq!(
            child.children[&"catalog".into()]["body"]
                .definition
                .nodes
                .iter()
                .filter(|node| node.kind == mf_runtime::ITERATION_KIND)
                .count(),
            1
        );

        // Exercise the actual native map, catalog and dispatch, not just example JSON.
        let replies = if let Some(name) = names.last() {
            vec![
                tool_reply(
                    json!([call(
                        "selected",
                        name,
                        json!({"operation":"add", "left":2.0, "right":3.0})
                    )]),
                    false,
                ),
                Reply::text("Runtime tools work"),
            ]
        } else {
            vec![Reply::text("Runtime tools work")]
        };
        let server = Server::start(replies);
        let (output, recording) = memory(definition, inputs(&server));
        assert_success(
            &output,
            "Runtime tools work",
            if names.is_empty() { 1 } else { 2 },
        );
        assert_catalog_once_outside_loop(&recording, names.len());
        let requests = server.requests();
        let advertised = requests[0]
            .body
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(advertised, names);
        if !names.is_empty() {
            assert_eq!(
                requests[1].body["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap(),
                &json!({"role":"tool", "tool_call_id":"selected", "content":"5.0"})
            );
        }
        assert_eq!(agent_definition().unwrap(), source);
    }
}

#[test]
fn calculator_parallel_calls_preserve_provider_order_schema_and_usage_in_both_modes() {
    for stream in [false, true] {
        let calls = json!([
            call(
                "addition",
                "calculator",
                json!({"operation":"add", "left":2.0, "right":3.0})
            ),
            call(
                "product",
                "calculator",
                json!({"operation":"multiply", "left":3.0, "right":4.0})
            )
        ]);
        let completion = if stream {
            Reply::stream_text("Five and twelve")
        } else {
            Reply::text("Five and twelve")
        };
        let server = Server::start(vec![tool_reply(calls.clone(), stream), completion]);
        let definition = configured_agent(calculator_tools());
        let mut args = inputs(&server);
        let question = args["params.messages"][0].clone();
        args["params.messages"] = json!([
            {"role":"system","content":"Use the calculator."},
            {"role":"user", "content":"Earlier question"},
            {"role":"assistant", "content":"Earlier answer"},
            question
        ]);
        let output = if stream {
            let mut definition = definition;
            definition.outputs.push(serde_json::from_value(json!({
                "name":"tool_call_delta", "node":"agent", "port":"tool_call_delta", "optional":true
            })).unwrap());
            let outputs = finite_stream(definition, args.clone());
            let terminal = terminal(&outputs);
            assert_success(terminal, "Five and twelve", 2);
            let deltas: Vec<_> = outputs
                .iter()
                .filter_map(|output| output.get("tool_call_delta"))
                .collect();
            assert_eq!(deltas.len(), 2);
            for (index, delta) in deltas.into_iter().enumerate() {
                assert_eq!(delta["model_call_id"], terminal["usages"][0]["call_id"]);
                assert_eq!(delta["index"], index);
                assert_eq!(delta["id"], calls[index]["id"]);
                assert_eq!(delta["name"], calls[index]["function"]["name"]);
                assert_eq!(delta["arguments"], calls[index]["function"]["arguments"]);
            }
            assert_eq!(
                outputs
                    .iter()
                    .filter_map(|output| output["answer"]["text"].as_str())
                    .collect::<String>(),
                "Five and twelve"
            );
            terminal.clone()
        } else {
            let (output, recording) = memory(definition, args.clone());
            assert_success(&output, "Five and twelve", 2);
            assert_catalog_once_outside_loop(&recording, 1);
            output
        };
        assert_eq!(
            output["messages"],
            json!([
                {"role":"assistant","content":"","tool_calls":[
                    {"id":"addition","name":"calculator","arguments":{"operation":"add","left":2.0,"right":3.0}},
                    {"id":"product","name":"calculator","arguments":{"operation":"multiply","left":3.0,"right":4.0}}
                ]},
                {"role":"tool","tool_call_id":"addition","content":"5.0"},
                {"role":"tool","tool_call_id":"product","content":"12.0"},
                {"role":"assistant","content":"Five and twelve"}
            ])
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_calculator_schema(&requests[0].body["tools"]);
        assert_eq!(requests[1].body["tools"], requests[0].body["tools"]);
        let initial = args["params.messages"].clone();
        assert_eq!(json!(messages(&requests[0])), initial);
        // Preserve the provider's multipart system/assistant content encoding.
        let mut continued = requests[0].body["messages"].as_array().unwrap().clone();
        continued.extend([
            json!({"role":"assistant", "tool_calls":calls}),
            json!({"role":"tool", "tool_call_id":"addition", "content":"5.0"}),
            json!({"role":"tool", "tool_call_id":"product", "content":"12.0"}),
        ]);
        // Compare the entire wire conversation, not just IDs or the last result.
        assert_eq!(requests[1].body["messages"], json!(continued));
        for request in requests {
            assert_eq!(request.body["model"], "example-model");
            assert_eq!(request.body["stream"].as_bool().unwrap_or(false), stream);
            assert!(request.headers.contains("Bearer synthetic-agent-key"));
        }
    }
}

#[test]
fn empty_agent_completes_a_direct_answer_without_advertising_tools() {
    let server = Server::start(vec![Reply::text("Direct answer")]);
    let (output, recording) = memory_with_portals(
        configured_agent(BTreeMap::new()),
        inputs(&server),
        [(
            "compaction".into(),
            json!({"context_window":0,"keep_recent_tokens":0}).into(),
        )]
        .into(),
    );
    assert_success(&output, "Direct answer", 1);
    assert_eq!(output["append"]["messages"], output["messages"]);
    assert!(output.get("replace_context").is_none());
    assert_eq!(
        output["messages"],
        json!([{"role":"assistant","content":"Direct answer"}])
    );
    assert_catalog_once_outside_loop(&recording, 0);
    let agent = root_agent_snapshot(&recording);
    assert_eq!(agent.inputs["params.messages"].as_str(), Some("[REDACTED]"));
    assert_eq!(
        agent.outputs["messages"],
        json!([{"role":"assistant","content":"Direct answer"}])
    );
    assert!(agent.outputs["usages"].is_array());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .body
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    );
    assert_eq!(
        json!(messages(&requests[0])),
        inputs(&server)["params.messages"]
    );
}

#[test]
fn large_transcripts_can_continue_after_a_tool_round() {
    let server = Server::start(vec![
        tool_reply(
            json!([call(
                "large-prefix",
                "calculator",
                json!({"operation":"add", "left":2.0, "right":3.0})
            )]),
            false,
        ),
        Reply::text("Continued answer"),
    ]);
    let mut args = inputs(&server);
    let long_prefix = "p".repeat(2 * 1024 * 1024);
    args["params.messages"][0]["content"] = long_prefix.clone().into();
    let (output, _) = memory(configured_agent(calculator_tools()), args);
    assert_success(&output, "Continued answer", 2);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body["messages"][0]["content"].as_str() == Some(long_prefix.as_str()));
    assert_eq!(
        requests[1].body["messages"][2],
        json!({"role":"tool", "tool_call_id":"large-prefix", "content":"5.0"})
    );
}

#[test]
fn agent_turn_forwards_finite_stream_answer_and_terminal_usage() {
    let server = Server::start(vec![Reply::stream_text("Direct streamed answer")]);
    let mut value = serde_json::to_value(agent_turn_definition().unwrap()).unwrap();
    select_local_sources(&mut value, &local_dependencies());
    let definition = serde_json::from_value(value).unwrap();
    let mut args = inputs(&server);
    args["params.messages"] = json!([{"role":"user", "content":"Hello"}]);
    let outputs = finite_stream(definition, args);
    let output = terminal(&outputs);
    assert_success(output, "Direct streamed answer", 1);
    assert_eq!(output["outcome"], "completed");
    assert_eq!(output["tool_calls"], json!([]));
    assert_eq!(
        outputs
            .iter()
            .filter_map(|output| output["answer"]["text"].as_str())
            .collect::<String>(),
        "Direct streamed answer"
    );
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn provider_failure_is_a_failed_agent_result_without_another_turn() {
    let mut reply = Reply::json(json!({"error":{"message":"PRIVATE_PROVIDER_SENTINEL"}}));
    reply.status = 401;
    let server = Server::start(vec![reply]);
    let (output, _) = memory(configured_agent(calculator_tools()), inputs(&server));
    assert_eq!(output["status"], "failed");
    assert_eq!(output["text"], "");
    assert_eq!(output["messages"], json!([]));
    let error = output["error"].as_str().unwrap();
    assert!(error.contains("401"), "{output}");
    assert!(!output.to_string().contains("PRIVATE_PROVIDER_SENTINEL"));
    assert!(!output.to_string().contains("synthetic-agent-key"));
    assert_eq!(output["usages"].as_array().unwrap().len(), 1);
    assert!(output["usages"][0]["error"].as_str().is_some());
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn later_model_failure_retains_completed_rounds_without_a_placeholder() {
    let mut unavailable = Reply::json(json!({"error":{"message":"Unavailable"}}));
    unavailable.status = 503;
    let mut overflow =
        Reply::json(json!({"error":{"code":"context_length_exceeded","message":"Input too long"}}));
    overflow.status = 400;
    let mut filtered: Value = serde_json::from_str(&Reply::text("").body).unwrap();
    filtered["choices"][0]["finish_reason"] = "content_filter".into();
    for failure in [unavailable, overflow, Reply::json(filtered)] {
        let server = Server::start(vec![
            tool_reply(
                json!([call(
                    "completed",
                    "calculator",
                    json!({"operation":"add","left":2.0,"right":3.0})
                )]),
                false,
            ),
            failure,
        ]);
        let (output, _) = memory(configured_agent(calculator_tools()), inputs(&server));
        assert_eq!(output["status"], "failed");
        assert_eq!(output["usages"].as_array().unwrap().len(), 2);
        assert_eq!(
            output["messages"],
            json!([
                {"role":"assistant","content":"","tool_calls":[
                    {"id":"completed","name":"calculator","arguments":{"operation":"add","left":2.0,"right":3.0}}
                ]},
                {"role":"tool","tool_call_id":"completed","content":"5.0"}
            ])
        );
        assert_eq!(server.requests().len(), 2);
    }
}

#[test]
fn native_agent_continues_through_nine_tool_rounds_to_the_final_answer() {
    const TOOL_ROUNDS: usize = 9;
    let replies = (0..TOOL_ROUNDS)
        .map(|round| {
            tool_reply(
                json!([call(
                    &format!("round-{round}"),
                    "calculator",
                    json!({"operation":"add", "left":2.0, "right":3.0})
                )]),
                false,
            )
        })
        .chain([Reply::text("Finished")])
        .collect();
    let server = Server::start(replies);
    let (output, recording) = memory(configured_agent(calculator_tools()), inputs(&server));
    assert_success(&output, "Finished", TOOL_ROUNDS + 1);
    let generated = output["messages"].as_array().unwrap();
    assert_eq!(generated.len(), 2 * TOOL_ROUNDS + 1);
    for (round, exchange) in generated.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(exchange[0]["role"], "assistant");
        assert_eq!(exchange[0]["tool_calls"][0]["id"], format!("round-{round}"));
        assert_eq!(
            exchange[1],
            json!({"role":"tool","tool_call_id":format!("round-{round}"),"content":"5.0"})
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), TOOL_ROUNDS + 1);
    for (round, request) in requests.iter().enumerate() {
        assert_eq!(request.body["tools"], requests[0].body["tools"]);
        assert_eq!(
            request.body["messages"].as_array().unwrap().len(),
            1 + round * 2
        );
        if round > 0 {
            assert_eq!(
                request.body["messages"][round * 2],
                json!({
                    "role":"tool", "tool_call_id":format!("round-{}", round - 1), "content":"5.0"
                })
            );
        }
    }
    assert_catalog_once_outside_loop(&recording, 1);
}

#[test]
fn context_configured_public_inputs_are_excluded_from_model_schema_and_call_records() {
    let server = Server::start(vec![
        tool_reply(
            json!([
                call(
                    "configured",
                    "calculator",
                    json!({"operation":"add","right":3.0})
                ),
                call(
                    "override",
                    "calculator",
                    json!({"operation":"add","left":99.0,"right":3.0})
                ),
            ]),
            false,
        ),
        Reply::text("The configured operand was used"),
    ]);
    let mut definition = configured_agent(calculator_tools());
    definition
        .nodes
        .iter_mut()
        .find(|node| node.id.as_str() == "params")
        .unwrap()
        .config["parameters"]["fixed_left"] = json!({"type":"double","secret":false});
    definition
        .nodes
        .iter_mut()
        .find(|node| node.id.as_str() == "tool_calculator")
        .unwrap()
        .config["inputs"] = json!({"left":{"$ref":"params.fixed_left"}});
    definition
        .order_edges
        .push(mf_runtime::OrderEdgeDefinition {
            from_node: "params".into(),
            to_node: "tool_calculator".into(),
        });
    let mut request = inputs(&server);
    request["params.fixed_left"] = json!(2.0);
    let (output, recording) = memory(definition, request);
    assert_success(&output, "The configured operand was used", 2);
    assert_catalog_once_outside_loop(&recording, 1);
    assert_eq!(output["messages"][1]["content"], "5.0");
    assert!(
        output["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("configured argument")
    );
    assert!(
        output["messages"][0]["tool_calls"][0]["arguments"]
            .get("left")
            .is_none()
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let parameters = &request.body["tools"][0]["function"]["parameters"];
        assert!(parameters["properties"].get("left").is_none());
        assert_eq!(parameters["required"], json!(["operation", "right"]));
    }
}

#[test]
fn unknown_and_invalid_tool_arguments_are_ordered_results_and_the_agent_can_recover() {
    let calls = json!([
        call("unknown", "missing", json!({})),
        call("array", "calculator", json!([])),
        call(
            "required",
            "calculator",
            json!({"operation":"add", "left":2.0})
        ),
        call(
            "wrong-type",
            "calculator",
            json!({"operation":"add", "left":"two", "right":3.0})
        ),
        call(
            "extra",
            "calculator",
            json!({"operation":"add", "left":2.0, "right":3.0, "extra":true})
        ),
        call(
            "valid",
            "calculator",
            json!({"operation":"add", "left":2.0, "right":3.0})
        )
    ]);
    let server = Server::start(vec![
        tool_reply(calls.clone(), false),
        Reply::text("Recovered"),
    ]);
    let (output, _) = memory(configured_agent(calculator_tools()), inputs(&server));
    assert_success(&output, "Recovered", 2);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body["tools"], requests[0].body["tools"]);
    let messages = requests[1].body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 8);
    let mut replayed_calls = calls.clone();
    // Rig 0.47 normalizes non-object tool arguments to `{}` when replaying to the wire.
    replayed_calls[1]["function"]["arguments"] = json!("{}");
    assert_eq!(
        messages[1],
        json!({"role":"assistant", "tool_calls":replayed_calls})
    );
    for (message, id) in messages[2..].iter().zip([
        "unknown",
        "array",
        "required",
        "wrong-type",
        "extra",
        "valid",
    ]) {
        assert_eq!(message["role"], "tool");
        assert_eq!(message["tool_call_id"], id);
    }
    let errors = messages[2..7]
        .iter()
        .map(|message| {
            serde_json::from_str::<Value>(message["content"].as_str().unwrap()).unwrap()["error"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(errors[0], "unknown tool");
    assert!(errors[1].contains("arguments must be a JSON object"));
    assert!(errors[2].contains("required"));
    assert!(errors[3].contains("left"));
    // A dynamic map caller cannot enumerate unexpected keys, so the report is
    // deliberately coarser than a compiled adapter's single-key message.
    assert!(errors[4].contains("unknown, secret, or configured argument"));
    assert_eq!(messages[7]["content"], "5.0");
}

fn literal_tool_result(content: &str) -> FlowTool {
    FlowTool {
        description: "Return a privately bound value.".into(),
        parameters: BTreeMap::new(),
        body: WorkflowDefinition::from_json(
            &json!({
                "version":"2026-10-28", "nodes":[{
                    "id":"params", "kind":"builtin.parameters", "config":{"parameters":{
                        "content":{"type":"string", "default":content, "secret":true}
                    }}
                }], "outputs":[{"name":"content", "node":"params", "port":"content"}]
            })
            .to_string(),
        )
        .unwrap(),
    }
}

#[test]
fn append_only_deepseek_uses_a_working_summary_without_publishing_it() {
    use mf_chat::{
        ChatHost, HostConfig, MessageUpdate, WorkflowProfile, display::CompactionStatus,
    };
    use mfn_deepseek::test_support as deepseek;
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    let release = Arc::new(AtomicBool::new(false));
    let mut summary = Reply::text("The page was inspected.");
    summary.fragments = Some(vec![vec![], summary.body.as_bytes().to_vec()]);
    summary.release_after_prefix = Some(release.clone());
    let model = Server::start(vec![
        tool_reply_with_usage(
            json!([call(
                "read",
                "fetch",
                json!({"url":"https://example.org/page"})
            )]),
            true,
            150,
        ),
        summary,
        Reply::stream_text("Found it."),
        Reply::stream_text("Next turn."),
    ]);
    let web = deepseek::Server::start(vec![deepseek::Reply::fetch("Page", "Original evidence.")]);
    let profile = WorkflowProfile::from_path("web", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-deepseek-flow.json"), arguments(json!({
        "params.llm_model":"fixture-model", "params.llm_base_url":model.base_url, "params.llm_api_key":"model-key",
        "params.deepseek_base_url":web.base_url, "params.deepseek_api_key":"tool-key"
    }))).unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_compaction.context_window = Some(120);
    config.automatic_compaction.reserve_tokens = 0;
    config.automatic_compaction.keep_recent_tokens = 0;
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("chat.sqlite");
    let host = ChatHost::open(&db, config.clone()).unwrap();
    let id = host
        .database()
        .create_session("web", None, Some("Manual".into()))
        .unwrap()
        .id;
    let job = host.submit(&id, "Read the page.").unwrap();
    model.wait_for_requests(2);
    let active = job.is_compacting();
    release.store(true, Ordering::Release);
    let completion = job.join().unwrap();
    assert!(active);
    assert!(matches!(
        completion.result.update,
        MessageUpdate::Append { .. }
    ));
    assert_eq!(
        completion.result.compaction_status(),
        Some(CompactionStatus::Attempted)
    );
    assert_eq!(completion.result.display_messages().len(), 3);
    assert_eq!(completion.result.usages.len(), 3);
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert!(messages(&requests[2]).iter().any(|m| {
        m["content"]
            .as_str()
            .unwrap_or("")
            .contains("The page was inspected.")
    }));
    assert!(!requests[2].body.to_string().contains("Original evidence."));
    host.close().unwrap();

    let host = ChatHost::open(&db, config).unwrap();
    let page = host.database().display_page(&id, 1, Some(0)).unwrap();
    assert_eq!(
        page.messages[0].compaction,
        Some(CompactionStatus::Attempted)
    );
    host.submit(&id, "Continue.").unwrap().join().unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].body.to_string().contains("Original evidence."));
    assert!(
        !requests[3]
            .body
            .to_string()
            .contains("The page was inspected.")
    );
    assert_eq!(web.requests().len(), 1);
}

#[test]
fn tool_round_checkpoint_waits_for_the_batch_then_pulls_steering_and_survives_settlement() {
    use mf_chat::{ChatHost, HostConfig, MessageUpdate, WorkflowProfile};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    const STEERING: &str = "Use the checkpoint and verify the result.";
    let release = Arc::new(AtomicBool::new(false));
    let mut summary = Reply::text("The two tools returned all the evidence.");
    summary.fragments = Some(vec![vec![], summary.body.as_bytes().to_vec()]);
    summary.release_after_prefix = Some(release.clone());
    let calculate = |id| {
        call(
            id,
            "calculator",
            json!({"operation":"add","left":2.0,"right":3.0}),
        )
    };
    let server = Server::start(vec![
        tool_reply_with_usage(
            json!([call("source", "read", json!({})), calculate("first")]),
            true,
            110,
        ),
        summary,
        tool_reply(json!([calculate("verify")]), true),
        Reply::stream_text("Verified"),
        Reply::stream_text("Next answer"),
    ]);
    let evidence = "original evidence; ".repeat(16);
    let mut tools = calculator_tools();
    tools.insert("read".into(), literal_tool_result(&evidence));
    let mut definition = configured_agent(tools);
    definition
        .outputs
        .retain(|port| matches!(port.name.as_ref(), "answer" | "append" | "replace_context"));
    let profile = WorkflowProfile::new("tools", definition, arguments(json!({
        "params.model":"example-model", "params.api_key":"synthetic-key", "params.base_url":server.base_url
    }))).unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_compaction.context_window = Some(120);
    config.automatic_compaction.reserve_tokens = 0;
    config.automatic_compaction.keep_recent_tokens = 0;
    let root = tempfile::tempdir().unwrap();
    let host = ChatHost::open(root.path().join("chat.sqlite"), config).unwrap();
    let session = host
        .database()
        .create_session("tools", None, Some("Named".into()))
        .unwrap()
        .id;
    let job = host.submit(&session, "Read and calculate").unwrap();
    server.wait_for_requests(2);
    let steering = job.steer(STEERING);
    release.store(true, Ordering::Release);
    steering.unwrap();
    let result = job.join().unwrap().result;
    assert_eq!(
        result
            .usages
            .iter()
            .map(|u| u.attribution.as_ref().unwrap().purpose.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["conversation", "compaction", "conversation", "conversation"]
    );
    let MessageUpdate::ReplaceContext {
        context_messages,
        display_messages,
    } = result.update
    else {
        panic!("expected the working checkpoint")
    };
    let display = serde_json::to_value(display_messages).unwrap();
    assert_eq!(display.as_array().unwrap().len(), 7);
    assert_eq!(
        display[1],
        json!({"role":"tool", "tool_call_id":"source", "content":evidence})
    );
    assert_eq!(display[2]["tool_call_id"], "first");
    assert_eq!(display[3], json!({"role":"user", "content":STEERING}));
    assert_eq!(display[5]["tool_call_id"], "verify");
    assert_eq!(display[6]["content"], "Verified");
    assert!(!display.to_string().contains("<summary>"));
    let context = serde_json::to_value(&context_messages).unwrap();
    assert_eq!(
        context,
        json!([
            context[0].clone(),
            {"role":"user", "content":STEERING},
            {"role":"assistant", "content":"", "tool_calls":[
                {"id":"verify", "name":"calculator", "arguments":{"operation":"add","left":2.0,"right":3.0}}
            ]},
            {"role":"tool", "tool_call_id":"verify", "content":"5.0"},
            {"role":"assistant", "content":"Verified"}
        ])
    );
    assert!(
        context[0]["content"]
            .as_str()
            .unwrap()
            .contains("<summary>\nThe two tools")
    );
    assert_eq!(
        host.database().model_context(&session).unwrap().messages,
        context_messages
    );
    host.submit(&session, "Next question")
        .unwrap()
        .join()
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let prompt = messages(&requests[1])[1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt.contains(&evidence) && prompt.contains("[Tool result]: 5.0"));
    assert!(!prompt.contains(STEERING));
    let continued = messages(&requests[2]);
    assert_eq!(continued.len(), 1);
    assert_eq!(continued[0]["role"], "user");
    let continued_content = continued[0]["content"].as_str().unwrap();
    assert!(continued_content.contains("<summary>\nThe two tools"));
    assert!(continued_content.ends_with(display[3]["content"].as_str().unwrap()));
    for request in &requests[2..] {
        assert!(!request.body["messages"].to_string().contains(&evidence));
    }
    assert_eq!(requests[3].body["messages"][2]["tool_call_id"], "verify");
    let next_turn = requests[4].body["messages"].as_array().unwrap();
    assert_eq!(next_turn[3]["role"], "assistant");
    assert_eq!(next_turn[3]["content"], "Verified");
    assert_eq!(
        next_turn[4],
        json!({"role":"user","content":"Next question"})
    );
    host.close().unwrap();
}

#[test]
fn failed_summary_keeps_tool_results_and_bills_the_attempt_without_a_retry() {
    let mut failure = Reply::json(json!({"error":{"message":"summary unavailable"}}));
    failure.status = 503;
    let server = Server::start(vec![
        tool_reply_with_usage(
            json!([call(
                "first",
                "calculator",
                json!({"operation":"add","left":2.0,"right":3.0})
            )]),
            false,
            64,
        ),
        failure,
        Reply::text("Used the original result"),
    ]);
    let (output, _) = memory_with_portals(
        configured_agent(calculator_tools()),
        inputs(&server),
        [(
            "compaction".into(),
            json!({"context_window":64,"reserve_tokens":0,"keep_recent_tokens":0}).into(),
        )]
        .into(),
    );
    assert_eq!(output["status"], "succeeded");
    assert!(output.get("replace_context").is_none());
    assert_eq!(output["append"]["messages"], output["messages"]);
    let usages = output["append"]["usages"].as_array().unwrap();
    assert_eq!(usages.len(), 3);
    assert_eq!(usages[1]["attribution"]["purpose"], "compaction");
    assert!(usages[1]["error"].is_string());
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2].body["messages"][2],
        json!({"role":"tool", "tool_call_id":"first", "content":"5.0"})
    );
}

#[test]
fn an_oversized_tool_batch_fails_with_its_evidence_and_no_continuation() {
    let content = "r".repeat(384);
    let tools = BTreeMap::from([("read".into(), literal_tool_result(&content))]);
    let server = Server::start(vec![tool_reply(
        json!([call("a", "read", json!({})), call("b", "read", json!({}))]),
        false,
    )]);
    let (output, recording) = memory_with_portals(
        configured_agent(tools),
        inputs(&server),
        [(
            "compaction".into(),
            json!({"context_window":192,"reserve_tokens":32,"keep_recent_tokens":0}).into(),
        )]
        .into(),
    );
    let result = &output["append"];
    assert_eq!(result["status"], "failed");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Latest tool-call batch")
    );
    assert!(output.get("replace_context").is_none());
    assert_eq!(result["usages"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["usages"][0]["attribution"]["purpose"],
        "conversation"
    );
    assert_eq!(
        result["messages"],
        json!([
            {"role":"assistant", "content":"", "tool_calls":[
                {"id":"a", "name":"read", "arguments":{}}, {"id":"b", "name":"read", "arguments":{}}
            ]},
            {"role":"tool", "tool_call_id":"a", "content":content},
            {"role":"tool", "tool_call_id":"b", "content":content}
        ])
    );
    assert_eq!(server.requests().len(), 1);
    let starts = |node: &str| {
        recording
            .iter()
            .filter(|event| {
                event.node.as_ref() == node && event.snapshot.outcome == SnapshotOutcome::Started
            })
            .count()
    };
    assert_eq!(starts("encode"), 2);
    assert_eq!(starts("steering"), 0);
}

#[test]
fn large_tool_results_continue_the_conversation_without_a_compaction_policy() {
    let tool = literal_tool_result(&"t".repeat(600 * 1024));
    let definition = configured_agent(BTreeMap::from([("large".into(), tool)]));
    for portals in [
        Default::default(),
        [("compaction".into(), Value::Null.into())].into(),
    ] {
        let server = Server::start(vec![
            tool_reply(json!([call("large-result", "large", json!({}))]), false),
            Reply::text("Large result received"),
        ]);
        let (output, _) = memory_with_portals(definition.clone(), inputs(&server), portals);
        assert_success(&output, "Large result received", 2);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].body["messages"][2]["content"]
                .as_str()
                .map(str::len),
            Some(600 * 1024)
        );
    }
}

#[test]
fn secret_tool_results_reach_the_model_but_not_agent_snapshots_or_catalog() {
    const SECRET: &str = "synthetic-private-agent-tool-result";
    let tool = literal_tool_result(SECRET);
    let server = Server::start(vec![
        tool_reply(json!([call("private-result", "private", json!({}))]), false),
        Reply::text("Private result received"),
    ]);
    let (output, recording) = memory(
        configured_agent(BTreeMap::from([("private".into(), tool)])),
        inputs(&server),
    );
    assert_success(&output, "Private result received", 2);
    assert_catalog_once_outside_loop(&recording, 1);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].body["tools"].to_string().contains(SECRET));
    assert_eq!(
        requests[0].body["tools"][0]["function"]["parameters"]["properties"],
        json!({})
    );
    assert_eq!(
        requests[1].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        &json!({"role":"tool", "tool_call_id":"private-result", "content":SECRET})
    );
    assert_eq!(output["messages"][1]["content"], SECRET);
    assert_eq!(
        root_agent_snapshot(&recording).outputs["messages"].as_str(),
        Some("[REDACTED]")
    );
    assert!(
        recording
            .iter()
            .any(|entry| entry.node.as_ref() == "dispatch")
    );
    for entry in recording {
        let serialized = serde_json::to_string(&entry.snapshot).unwrap();
        assert!(!serialized.contains(SECRET), "{}: {serialized}", entry.node);
    }
}

#[test]
fn malformed_provider_calls_fail_without_tool_dispatch_or_retry() {
    for calls in [
        json!([call(
            " ",
            "calculator",
            json!({"operation":"add", "left":2.0, "right":3.0})
        )]),
        json!([call("blank-name", " ", json!({}))]),
    ] {
        let server = Server::start(vec![tool_reply(calls, false)]);
        let (output, recording) = memory(configured_agent(calculator_tools()), inputs(&server));
        assert_eq!(output["status"], "failed", "{output}");
        assert!(!output["error"].as_str().unwrap().is_empty());
        assert_eq!(output["usages"].as_array().unwrap().len(), 1);
        assert_eq!(server.requests().len(), 1);
        assert!(
            recording
                .iter()
                .all(|entry| entry.node.as_ref() != "calculate")
        );
    }

    // Broken JSON tool arguments surface as a non-object argument string so the
    // agent loop feeds back a structured error and can self-correct without running the tool.
    let server = Server::start(vec![
        tool_reply(
            json!([{"id":"invalid-json", "type":"function", "function":{"name":"calculator", "arguments":"{"}}]),
            false,
        ),
        Reply::text("Recovered after invalid JSON"),
    ]);
    let (output, recording) = memory(configured_agent(calculator_tools()), inputs(&server));
    assert_success(&output, "Recovered after invalid JSON", 2);
    assert!(
        recording
            .iter()
            .all(|entry| entry.node.as_ref() != "calculate")
    );
    let requests = server.requests();
    let last_tool = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(last_tool["role"], "tool");
    assert_eq!(last_tool["tool_call_id"], "invalid-json");
    assert!(
        last_tool["content"]
            .as_str()
            .unwrap()
            .contains("arguments must be a JSON object")
    );
}

#[test]
fn agent_timeout_ms_bounds_model_turns() {
    let mut delayed = Reply::text("Delayed answer");
    delayed.header_delay = std::time::Duration::from_millis(250);
    let server = Server::start(vec![delayed.clone(), delayed]);

    let mut short = inputs(&server);
    short["params.timeout_ms"] = json!(50);
    let (failed, _) = memory(configured_agent(calculator_tools()), short);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|message| message.to_lowercase().contains("deadline")
                || message.to_lowercase().contains("timeout")),
        "{failed}"
    );
    assert_eq!(failed["usages"].as_array().unwrap().len(), 1);

    let mut generous = inputs(&server);
    generous["params.timeout_ms"] = json!(5_000);
    let (succeeded, _) = memory(configured_agent(calculator_tools()), generous);
    assert_success(&succeeded, "Delayed answer", 1);
}

#[test]
fn agent_passes_user_agent_portal_to_turns_and_falls_back_to_default() {
    let server = Server::start(vec![
        Reply::text("Portal agent answer"),
        Reply::text("Default agent answer"),
    ]);
    let definition = configured_agent(calculator_tools());

    let (portal_out, _) = memory_with_portals(
        definition.clone(),
        inputs(&server),
        [(
            "user_agent".into(),
            mf_runtime::ValueRef::from("agent-portal/2.5 (macos; aarch64)"),
        )]
        .into(),
    );
    assert_success(&portal_out, "Portal agent answer", 1);

    let (default_out, _) = memory_with_portals(definition, inputs(&server), Default::default());
    assert_success(&default_out, "Default agent answer", 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("user-agent"),
        Some("agent-portal/2.5 (macos; aarch64)")
    );
    assert_eq!(
        requests[1].header("user-agent"),
        Some(mfn_llm::default_user_agent().as_str())
    );
}

#[test]
fn nested_agent_tool_calls_run_in_parallel_for_sync_and_streaming_runs() {
    fn subagent_tool(server: &Server) -> FlowTool {
        let mut definition = configured_agent(calculator_tools());
        let mut value = serde_json::to_value(&definition).unwrap();
        let nodes = value["nodes"].as_array_mut().unwrap();
        // Keep `params` as the single startup node with public `task` and private api_key.
        nodes.retain(|node| node["id"] != "params");
        nodes.extend([
            json!({
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "task": {"type": "string", "secret": false},
                        "api_key": {"type": "string", "default": "synthetic-subagent-key"}
                    }
                }
            }),
            json!({
                "id": "sub_messages",
                "kind": "builtin.code",
                "config": {
                    "language": "cel",
                    "inputs": {"task": "string"},
                    "code": {"content": "[{'role': 'user', 'content': task}]"}
                },
                "inputs": {"task": {"$ref": "params.task"}}
            }),
            json!({
                "id": "sub_model",
                "kind": "builtin.constant",
                "config": {"value": "sub-model"}
            }),
            json!({
                "id": "sub_base_url",
                "kind": "builtin.constant",
                "config": {"value": server.base_url}
            }),
            json!({
                "id": "sub_timeout",
                "kind": "builtin.constant",
                "config": {"value": 300000}
            }),
        ]);
        let agent = nodes.iter_mut().find(|node| node["id"] == "agent").unwrap();
        agent["inputs"]["params.messages"] = json!({"$ref": "sub_messages.content"});
        agent["inputs"]["params.model"] = json!({"$ref": "sub_model.value"});
        agent["inputs"]["params.base_url"] = json!({"$ref": "sub_base_url.value"});
        agent["inputs"]["params.api_key"] = json!({"$ref": "params.api_key"});
        agent["inputs"]["params.timeout_ms"] = json!({"$ref": "sub_timeout.value"});
        // Order constant setup after `params` so `params` is the sole startup node.
        value["edges"] = json!([
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator"},
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator_description"},
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator_parameters"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_model"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_base_url"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_timeout"}
        ]);
        value["outputs"] = json!([{"name": "result", "node": "agent", "port": "text"}]);
        definition = serde_json::from_value(value).unwrap();
        FlowTool {
            description: "Delegate a calculation task to a nested mf-chat.agent.".into(),
            parameters: serde_json::from_value(json!({
                "task": {"description": "Task description for the sub-agent."}
            }))
            .unwrap(),
            body: definition,
        }
    }

    for streaming in [false, true] {
        let root_server = Server::start(vec![
            tool_reply(
                json!([
                    call("sub-a", "sub_a", json!({"task": "add 2 and 3"})),
                    call("sub-b", "sub_b", json!({"task": "multiply 3 and 4"}))
                ]),
                streaming,
            ),
            if streaming {
                Reply::stream_text("Combined 5 and 12")
            } else {
                Reply::text("Combined 5 and 12")
            },
        ]);
        let sub_a_server = Server::start(vec![
            tool_reply(
                json!([call(
                    "calc-a",
                    "calculator",
                    json!({"operation": "add", "left": 2.0, "right": 3.0})
                )]),
                false,
            ),
            Reply::text("Sub A got 5"),
        ]);
        let sub_b_server = Server::start(vec![
            tool_reply(
                json!([call(
                    "calc-b",
                    "calculator",
                    json!({"operation": "multiply", "left": 3.0, "right": 4.0})
                )]),
                false,
            ),
            Reply::text("Sub B got 12"),
        ]);

        let root = configured_agent(BTreeMap::from([
            ("sub_a".into(), subagent_tool(&sub_a_server)),
            ("sub_b".into(), subagent_tool(&sub_b_server)),
        ]));
        let output = if streaming {
            let outputs = finite_stream(root, inputs(&root_server));
            terminal(&outputs).clone()
        } else {
            memory(root, inputs(&root_server)).0
        };
        assert_success(&output, "Combined 5 and 12", 2);
        assert_eq!(sub_a_server.requests().len(), 2);
        assert_eq!(sub_b_server.requests().len(), 2);
        let root_requests = root_server.requests();
        assert_eq!(root_requests.len(), 2);
        let second_turn_messages = root_requests[1].body["messages"].as_array().unwrap();
        assert!(second_turn_messages.iter().any(|message| {
            message["role"] == "tool"
                && message["tool_call_id"] == "sub-a"
                && message["content"] == "{\"result\":\"Sub A got 5\"}"
        }));
        assert!(second_turn_messages.iter().any(|message| {
            message["role"] == "tool"
                && message["tool_call_id"] == "sub-b"
                && message["content"] == "{\"result\":\"Sub B got 12\"}"
        }));
    }
}

#[test]
fn nested_agent_subagents_support_independent_scoped_compaction_portals() {
    fn subagent_tool(server: &Server) -> FlowTool {
        let mut definition = configured_agent(calculator_tools());
        let mut value = serde_json::to_value(&definition).unwrap();
        let nodes = value["nodes"].as_array_mut().unwrap();
        nodes.retain(|node| node["id"] != "params");
        nodes.extend([
            json!({
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "task": {"type": "string", "secret": false},
                        "api_key": {"type": "string", "default": "synthetic-subagent-key"}
                    }
                }
            }),
            json!({
                "id": "sub_messages",
                "kind": "builtin.code",
                "config": {
                    "language": "cel",
                    "inputs": {"task": "string"},
                    "code": {"content": "[{'role': 'user', 'content': task}]"}
                },
                "inputs": {"task": {"$ref": "params.task"}}
            }),
            json!({
                "id": "sub_model",
                "kind": "builtin.constant",
                "config": {"value": "sub-model"}
            }),
            json!({
                "id": "sub_base_url",
                "kind": "builtin.constant",
                "config": {"value": server.base_url}
            }),
            json!({
                "id": "sub_timeout",
                "kind": "builtin.constant",
                "config": {"value": 300000}
            }),
        ]);
        let agent = nodes.iter_mut().find(|node| node["id"] == "agent").unwrap();
        agent["inputs"]["params.messages"] = json!({"$ref": "sub_messages.content"});
        agent["inputs"]["params.model"] = json!({"$ref": "sub_model.value"});
        agent["inputs"]["params.base_url"] = json!({"$ref": "sub_base_url.value"});
        agent["inputs"]["params.api_key"] = json!({"$ref": "params.api_key"});
        agent["inputs"]["params.timeout_ms"] = json!({"$ref": "sub_timeout.value"});
        value["edges"] = json!([
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator"},
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator_description"},
            {"from_node": "params", "from_output": "task", "to_node": "tool_calculator_parameters"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_model"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_base_url"},
            {"from_node": "params", "from_output": "task", "to_node": "sub_timeout"}
        ]);
        value["outputs"] = json!([{"name": "result", "node": "agent", "port": "text"}]);
        definition = serde_json::from_value(value).unwrap();
        FlowTool {
            description: "Delegate a task to a nested mf-chat.agent.".into(),
            parameters: serde_json::from_value(json!({
                "task": {"description": "Task description for the sub-agent."}
            }))
            .unwrap(),
            body: definition,
        }
    }

    let root_server = Server::start(vec![
        tool_reply(
            json!([
                call("sub-compact", "sub_compact", json!({"task": "compact me"})),
                call(
                    "sub-disabled",
                    "sub_disabled",
                    json!({"task": "no compact"})
                )
            ]),
            false,
        ),
        Reply::text("Parent combined results"),
    ]);
    // sub_compact has a tight context_window (64) and reports prompt_tokens=200 on turn 1,
    // triggering its own compaction call (turn 2) before answering (turn 3).
    let sub_compact_server = Server::start(vec![
        tool_reply_with_usage(
            json!([call(
                "calc-a",
                "calculator",
                json!({"operation": "add", "left": 2.0, "right": 3.0})
            )]),
            false,
            200,
        ),
        Reply::text("Compacted sub-agent history"),
        Reply::text("Compact subagent got 5"),
    ]);
    // sub_disabled overrides compaction to null, so prompt_tokens=200 does NOT trigger compaction.
    let sub_disabled_server = Server::start(vec![
        tool_reply_with_usage(
            json!([call(
                "calc-b",
                "calculator",
                json!({"operation": "multiply", "left": 3.0, "right": 4.0})
            )]),
            false,
            200,
        ),
        Reply::text("Uncompacted subagent got 12"),
    ]);

    let mut root_value = serde_json::to_value(configured_agent(BTreeMap::from([
        ("sub_compact".into(), subagent_tool(&sub_compact_server)),
        ("sub_disabled".into(), subagent_tool(&sub_disabled_server)),
    ])))
    .unwrap();
    let nodes = root_value["nodes"].as_array_mut().unwrap();
    nodes
        .iter_mut()
        .find(|node| node["id"] == "tool_sub_compact")
        .unwrap()["config"]["portals"] = json!({
        "compaction": {"context_window": 64, "reserve_tokens": 0, "keep_recent_tokens": 0},
        "user_agent": "sub-compact-ua/1.0"
    });
    nodes
        .iter_mut()
        .find(|node| node["id"] == "tool_sub_disabled")
        .unwrap()["config"]["portals"] = json!({
        "compaction": null
    });
    let root: WorkflowDefinition = serde_json::from_value(root_value).unwrap();

    // Parent has a generous context_window so parent itself does not compact, plus its own UA.
    let (output, _) = memory_with_portals(
        root,
        inputs(&root_server),
        BTreeMap::from([
            (
                "compaction".into(),
                json!({"context_window": 100_000, "reserve_tokens": 0, "keep_recent_tokens": 0})
                    .into(),
            ),
            ("user_agent".into(), "parent-ua/1.0".into()),
        ]),
    );
    assert_success(&output, "Parent combined results", 2);

    // sub_compact ran: turn 1 -> compaction summary -> turn 2, all with its scoped user_agent.
    let compact_requests = sub_compact_server.requests();
    assert_eq!(compact_requests.len(), 3);
    assert!(
        compact_requests
            .iter()
            .all(|req| req.header("user-agent") == Some("sub-compact-ua/1.0"))
    );
    assert!(
        compact_requests[2].body["messages"][0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("Compacted sub-agent history")),
        "{}",
        compact_requests[2].body["messages"]
    );

    // sub_disabled skipped compaction and inherited parent's user_agent.
    let disabled_requests = sub_disabled_server.requests();
    assert_eq!(disabled_requests.len(), 2);
    assert!(
        disabled_requests
            .iter()
            .all(|req| req.header("user-agent") == Some("parent-ua/1.0"))
    );

    // Parent kept its own user_agent and did not compact.
    let root_requests = root_server.requests();
    assert_eq!(root_requests.len(), 2);
    assert!(
        root_requests
            .iter()
            .all(|req| req.header("user-agent") == Some("parent-ua/1.0"))
    );
}
