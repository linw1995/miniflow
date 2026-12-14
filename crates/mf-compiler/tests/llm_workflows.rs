#![cfg(unix)]
#[path = "common/snapshots.rs"]
mod snapshots;
use snapshots::Snapshots;
mod common;

extern crate mfn_code as _;
extern crate mfn_core as _;
extern crate mfn_llm as _;

use mf_compiler::{
    CompileRequest, NodeRegistry, RunnerOptions, SupportPackages, WorkflowDefinition,
    compile_definition, compile_project_with_options, instantiate_compiled, instantiate_stream,
};
use mf_runtime::{ExecutionContext, FlowRuntime, StreamOptions, WorkflowArguments};
use mfn_llm::test_support::{Reply, Server, messages};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn arguments(value: &Value) -> WorkflowArguments {
    WorkflowArguments::from_json(value.to_string().as_bytes()).unwrap()
}

fn memory(definition: &WorkflowDefinition, inputs: &Value) -> Vec<Value> {
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(definition, &registry).unwrap();
    if definition.execution.is_some() {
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
        let mut results = vec![];
        while let Some(output) = instance.recv().unwrap() {
            results.push(serde_json::to_value(output.outputs).unwrap());
        }
        results
    } else {
        let flow = instantiate_compiled(&plan, &registry).unwrap();
        let recording = Snapshots::memory();
        let mut context = ExecutionContext::default();
        context.set_snapshot_recorder(recording.recorder());
        let mut results = Vec::new();
        for inputs in inputs
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(inputs))
        {
            context.set_workflow_arguments(arguments(inputs));
            let output = flow.execute_in_context(&mut context).unwrap();
            if inputs.get("params.api_key").is_some() {
                let snapshot = recording.current();
                let params = snapshot.node(&[], "params").unwrap();
                assert_eq!(params.inputs["api_key"], json!("[REDACTED]"));
                assert_eq!(params.outputs["api_key"], json!("[REDACTED]"));
            }
            results.push(serde_json::to_value(output).unwrap());
        }
        results
    }
}

fn parameter_definition() -> Value {
    let mut value: Value =
        serde_json::from_str(include_str!("../../../examples/llm-parameters.json")).unwrap();
    value["dependencies"] = dependencies();
    value
}

#[test]
fn parameter_templates_configure_memory_and_standalone_llm_requests() {
    fn stable(mut outputs: Vec<Value>) -> Vec<Value> {
        for output in &mut outputs {
            for usage in output["usages"].as_array_mut().unwrap() {
                let usage = usage.as_object_mut().unwrap();
                usage.remove("call_id");
                usage.remove("started_at");
            }
        }
        outputs
    }
    let first = Server::start(vec![Reply::text("first"); 6]);
    let second = Server::start(vec![Reply::text("second"); 3]);
    let mut definition = parameter_definition();
    definition["nodes"][0]["config"]["parameters"]["call_attribution"] =
        json!({"type":"object", "secret":false});
    definition["nodes"][1]["config"]["attribution"] = json!({"$ref":"params.call_attribution"});
    definition["outputs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"usages", "node":"chat", "port":"usages"}));
    let root = tempfile::tempdir().unwrap();
    let executable = compile(&definition, root.path());
    assert!(first.requests().is_empty());
    let mut invocations = Vec::new();
    let mut expected = Vec::new();
    for (server, key, model, profile, temperature, max_tokens) in [
        (
            &first,
            "synthetic-first-key",
            "first-model",
            Some("quality"),
            0.1,
            16,
        ),
        (
            &second,
            "synthetic-second-key",
            "second-model",
            Some("economy"),
            0.8,
            32,
        ),
        (&first, "synthetic-first-key", "first-model", None, 0.1, 16),
    ] {
        let mut attribution = json!({"purpose":"conversation"});
        if let Some(profile) = profile {
            attribution["profile"] = profile.into();
        }
        let inputs = json!({"params.api_key":key, "params.base_url":server.base_url,
            "params.model":model, "params.messages":[{"role":"user","content":"Hello"}], "params.temperature":temperature,
            "params.max_tokens":max_tokens, "params.call_attribution":attribution});
        let output = stable(run(&executable, &inputs));
        assert_eq!(output[0]["usages"][0]["attribution"], attribution);
        assert_eq!(output, stable(run_memory(&definition, &inputs)));
        expected.extend(output);
        invocations.push(inputs);
        for request in server.requests() {
            assert!(request.headers.contains(&format!("Bearer {key}")));
            assert_eq!(request.body["model"], model);
            assert_eq!(request.body["temperature"], temperature);
            assert_eq!(request.body["max_tokens"], max_tokens);
            assert!(request.body.get("attribution").is_none());
            if let Some(profile) = profile {
                assert!(!request.body.to_string().contains(profile));
            }
        }
    }
    assert_eq!(
        stable(run_memory(&definition, &json!(invocations))),
        expected
    );
    assert_eq!(first.requests().len(), 6);
    assert_eq!(second.requests().len(), 3);
    assert!(
        first.requests()[2]
            .headers
            .contains("Bearer synthetic-first-key")
    );
    assert!(
        second.requests()[2]
            .headers
            .contains("Bearer synthetic-second-key")
    );
    assert_eq!(second.requests()[2].body["model"], "second-model");
}

#[test]
fn empty_parameter_credentials_omit_authorization() {
    let server = Server::start(vec![Reply::text("reply"); 2]);
    let definition = parameter_definition();
    let root = tempfile::tempdir().unwrap();
    let executable = compile(&definition, root.path());
    let inputs = json!({
        "params.api_key": "",
        "params.base_url": server.base_url,
        "params.model": "example-model",
        "params.messages": [{"role": "user", "content": "Hello"}]
    });
    let expected = run_memory(&definition, &inputs);
    assert_eq!(run(&executable, &inputs), expected);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(
            !request
                .headers
                .to_ascii_lowercase()
                .contains("authorization:"),
            "{}",
            request.headers
        );
    }
}

#[test]
fn config_references_require_known_explicit_predecessors() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut definition = parameter_definition();
    definition["nodes"][1]["config"]["model"] = json!({"$ref":"params.missing"});
    let error =
        compile_definition(&serde_json::from_value(definition).unwrap(), &registry).unwrap_err();
    assert!(error.to_string().contains("is unknown"), "{error}");
    let mut definition = parameter_definition();
    definition["edges"] = json!([]);
    definition["nodes"][1]
        .as_object_mut()
        .unwrap()
        .remove("inputs");
    let error =
        compile_definition(&serde_json::from_value(definition).unwrap(), &registry).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires an explicit dependency"),
        "{error}"
    );
}

#[test]
fn invalid_dynamic_configuration_retains_safe_typed_errors() {
    use std::error::Error;
    let registry = NodeRegistry::from_inventory().unwrap();
    for (field, value) in [
        ("temperature", json!("synthetic-secret-value")),
        ("base_url", json!("file:///synthetic-secret-value")),
        ("model", json!(" ")),
        ("max_tokens", json!(0)),
        ("timeout_ms", json!(0)),
        ("attribution", json!({"profile":"synthetic-secret-value"})),
    ] {
        let mut definition = parameter_definition();
        definition["nodes"][0]["config"]["parameters"]["invalid"] = json!({"type":"any"});
        definition["nodes"][1]["config"]["base_url"] = json!("http://127.0.0.1:9/v1");
        definition["nodes"][1]["config"][field] = json!({"$ref":"params.invalid"});
        let plan =
            compile_definition(&serde_json::from_value(definition).unwrap(), &registry).unwrap();
        let flow = instantiate_compiled(&plan, &registry).unwrap();
        let recording = Snapshots::memory();
        let mut context = ExecutionContext::default();
        context.set_snapshot_recorder(recording.recorder());
        context.set_workflow_arguments(arguments(&json!({"params.api_key":"synthetic-key", "params.messages":[{"role":"user","content":"Hello"}], "params.invalid":value})));
        let error = flow.execute_in_context(&mut context).unwrap_err();
        let snapshot = recording.current();
        assert_eq!(
            snapshot.node(&[], "params").unwrap().outputs["invalid"],
            json!("[REDACTED]")
        );
        let mut source: &dyn Error = &error;
        let mut typed = false;
        let mut configuration_error = false;
        loop {
            typed |= source.is::<mf_runtime::InputDecodeError>();
            configuration_error |= matches!(
                source.downcast_ref::<mfn_llm::LlmExecutionError>(),
                Some(mfn_llm::LlmExecutionError::Configuration { .. })
            );
            assert!(!source.to_string().contains("synthetic-secret-value"));
            assert!(!format!("{source:?}").contains("synthetic-secret-value"));
            match source.source() {
                Some(next) => source = next,
                None => break,
            }
        }
        assert!(
            configuration_error,
            "expected configuration validation for {field}: {error}"
        );
        if field == "temperature" {
            assert!(typed);
        }
    }
}

#[test]
#[ignore = "invoked as an isolated credential subprocess"]
fn memory_probe() {
    let definition =
        WorkflowDefinition::from_json(&std::env::var("MINIFLOW_LLM_DEFINITION").unwrap()).unwrap();
    let inputs: Value =
        serde_json::from_str(&std::env::var("MINIFLOW_LLM_INPUTS").unwrap()).unwrap();
    println!("MEMORY_RESULT:{}", json!(memory(&definition, &inputs)));
}

fn run_memory(value: &Value, inputs: &Value) -> Vec<Value> {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "memory_probe", "--ignored", "--nocapture"])
        .env("MINIFLOW_LLM_DEFINITION", value.to_string())
        .env("MINIFLOW_LLM_INPUTS", inputs.to_string())
        .env("OPENAI_API_KEY", "synthetic-key")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let output = String::from_utf8(output.stdout).unwrap();
    serde_json::from_str(
        output
            .lines()
            .find_map(|line| line.strip_prefix("MEMORY_RESULT:"))
            .unwrap(),
    )
    .unwrap()
}

fn configure(value: &mut Value, server: &Server) {
    if let Some(nodes) = value.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            if node["kind"] == "builtin.llm" {
                node["config"] = json!({"model": "example-model", "base_url": server.base_url, "api_key_env": "OPENAI_API_KEY"});
            }
            if let Some(body) = node
                .get_mut("config")
                .and_then(|value| value.get_mut("body"))
            {
                configure(body, server);
            }
        }
    }
}

fn dependencies() -> Value {
    json!({
        "core": {"package": "mfn-core", "path": common::crates_dir().join("builtin-nodes/core")},
        "llm": {"package": "mfn-llm", "path": common::crates_dir().join("builtin-nodes/llm")},
        "code": {"package":"mfn-code", "path": common::crates_dir().join("builtin-nodes/code")}
    })
}

fn compile(value: &Value, root: &Path) -> std::path::PathBuf {
    let definition = root.join("flow.json");
    let output = root.join("flow");
    fs::write(&definition, value.to_string()).unwrap();
    compile_project_with_options(
        &CompileRequest {
            definition: &definition,
            output: &output,
            locked: false,
            build_dir: Some(&root.join("build")),
            support: &SupportPackages::Local {
                crates_dir: common::crates_dir(),
            },
        },
        &RunnerOptions { telemetry: false },
    )
    .unwrap();
    output
}

fn run(executable: &Path, inputs: &Value) -> Vec<Value> {
    let output = Command::new(executable)
        .current_dir(executable.parent().unwrap())
        .args(["--inputs", &inputs.to_string()])
        .env_clear()
        .env("PATH", "")
        .env("OPENAI_API_KEY", "synthetic-key")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn llm_workflows_match_memory_and_standalone_runners() {
    let workspace = common::crates_dir().parent().unwrap().to_owned();
    let cases = [
        (
            serde_json::from_str::<Value>(
                &fs::read_to_string(workspace.join("examples/llm-terminal.json")).unwrap(),
            )
            .unwrap(),
            json!({"chat.messages":[{"role":"system","content":"Answer briefly"},{"role":"user","content":"prior"},{"role":"assistant","content":"earlier reply"},{"role":"user","content":"Hello"}]}),
            1,
        ),
        (
            serde_json::from_str::<Value>(
                &fs::read_to_string(workspace.join("examples/llm-loop.json")).unwrap(),
            )
            .unwrap(),
            json!({"repeat.prompt":"Hello", "repeat.history":[], "repeat.text":""}),
            2,
        ),
        (
            json!({"version": "2026-10-03", "nodes": [{"id": "iteration", "kind": "builtin.iteration", "config": {"mode": "parallel", "on_error": "terminate", "body": {"version":"2026-10-03", "dependencies":{}, "nodes": [{"id": "chat", "kind": "builtin.llm", "inputs":{"messages":{"$ref":"%iteration.item"}}}],  "outputs": [{"name":"result", "node": "chat", "port": "text"}]}}}], "outputs": [{"name": "results", "node": "iteration", "port": "results"}]}),
            json!({"iteration.items":[[{"role":"user","content":"one"}],[{"role":"user","content":"two"}]]}),
            2,
        ),
    ];
    for (mut value, inputs, calls) in cases {
        let server = Server::start(vec![Reply::text("reply"); calls * 2]);
        value["dependencies"] = dependencies();
        configure(&mut value, &server);
        if value["nodes"][0]["kind"] == "builtin.llm" {
            value["outputs"].as_array_mut().unwrap().extend([
                json!({"name": "usage", "node": "chat", "port": "usage", "optional": true}),
                json!({"name": "finish_reason", "node": "chat", "port": "finish_reason", "optional": true}),
            ]);
        }
        let root = tempfile::tempdir().unwrap();
        let executable = compile(&value, root.path());
        assert!(
            server.requests().is_empty(),
            "compilation must not execute the model"
        );
        let expected = run_memory(&value, &inputs);
        fs::remove_file(root.path().join("flow.json")).unwrap();
        fs::remove_dir_all(root.path().join("build")).unwrap();
        let generated = run(&executable, &inputs);
        assert_eq!(generated, expected);
        assert_eq!(server.requests().len(), calls * 2);
        if value["nodes"][0]["kind"] == "builtin.llm" {
            assert_eq!(generated[0]["finish_reason"], "stop");
            assert_eq!(
                generated[0]["usage"],
                json!({"input_tokens": 2, "output_tokens": 1, "total_tokens": 3})
            );
            let expected_messages = json!([
                {"role": "system", "content": "Answer briefly"},
                {"role": "user", "content": "prior"},
                {"role": "assistant", "content": "earlier reply"},
                {"role": "user", "content": "Hello"}
            ]);
            for request in server.requests() {
                assert_eq!(json!(messages(&request)), expected_messages);
            }
        }
        if value["nodes"][0]["kind"] == "loop.run" {
            assert_eq!(generated[0]["history"].as_array().unwrap().len(), 4);
            assert_eq!(messages(&server.requests()[1]).len(), 3);
        }
    }
}

#[test]
fn tool_calls_and_results_round_trip_in_memory_and_standalone_runners() {
    fn stabilize(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    match name.as_str() {
                        "call_id" | "model_call_id" => *value = json!("generated"),
                        "started_at" => *value = json!(0),
                        _ => stabilize(value),
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(stabilize),
            _ => {}
        }
    }
    let calls = json!([
        {"id":"call_lookup_42","type":"function","function":{"name":"lookup","arguments":"{\"id\":42}"}},
        {"id":"call_lookup_43","type":"function","function":{"name":"lookup","arguments":"{\"id\":43}"}}
    ]);
    let unary = Reply::json(json!({
        "id":"tool-response", "object":"chat.completion", "created":0, "model":"example-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":calls},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
    }));
    let mut streamed = Reply::stream_text("");
    let mut streamed_calls = calls.clone();
    for (index, call) in streamed_calls
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        call["index"] = json!(index);
    }
    let chunk = json!({"id":"tool-response","object":"chat.completion.chunk","created":0,"model":"example-model","choices":[{"index":0,"delta":{"tool_calls":streamed_calls},"finish_reason":null}]});
    let finish = json!({"id":"tool-response","object":"chat.completion.chunk","created":0,"model":"example-model","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}});
    streamed.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
    for (stream, reply) in [(false, unary), (true, streamed)] {
        let completion = if stream {
            Reply::stream_text("Both items are available")
        } else {
            Reply::text("Both items are available")
        };
        let server = Server::start(vec![reply.clone(), reply, completion.clone(), completion]);
        let mut definition: Value =
            serde_json::from_str(include_str!("../../../examples/llm-tools.json")).unwrap();
        definition["dependencies"] = dependencies();
        definition["nodes"][0]["config"] = json!({"model":"example-model","base_url":server.base_url,"api_key_env":"OPENAI_API_KEY"});
        definition["nodes"][0]["inputs"] = json!({
            "messages":{"$ref":"params.messages"},
            "tools":{"$ref":"params.tools"},
            "tool_results":{"$ref":"params.tool_results"}
        });
        definition["nodes"].as_array_mut().unwrap().push(json!({
            "id":"params","kind":"builtin.parameters","config":{"parameters":{
                "messages":{"type":{"list":"object"},"secret":false},
                "tools":{"type":{"list":"object"},"default":[],"secret":false},
                "tool_results":{"type":{"list":"object"},"default":[],"secret":false}
            }}
        }));
        if stream {
            definition["execution"] = json!({});
            definition["nodes"].as_array_mut().unwrap().extend([
                json!({"id":"text_preview","kind":"builtin.identity","inputs":{"input":{"$ref":"model.delta"}}}),
                json!({"id":"tool_preview","kind":"builtin.identity","inputs":{"input":{"$ref":"model.tool_call"}}}),
            ]);
            definition["outputs"].as_array_mut().unwrap().extend([
                json!({"name":"text_delta","node":"text_preview","port":"value","optional":true}),
                json!({"name":"tool_delta","node":"tool_preview","port":"value","optional":true}),
            ]);
        }
        let inputs = json!({
            "params.messages":[{"role":"user","content":"Look up 42 and 43"}],
            "params.tools":[{"name":"lookup","description":"Look up an item","input_schema":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}}]
        });
        let root = tempfile::tempdir().unwrap();
        let executable = compile(&definition, root.path());
        assert!(server.requests().is_empty());
        let mut memory = run_memory(&definition, &inputs);
        let mut generated = run(&executable, &inputs);
        for outputs in [&mut memory, &mut generated] {
            outputs.iter_mut().for_each(stabilize);
            outputs.sort_by_key(Value::to_string);
        }
        assert_eq!(memory, generated);
        let terminal = generated
            .iter()
            .find(|output| output.get("outcome").is_some())
            .unwrap();
        assert_eq!(terminal["outcome"], "tool_calls");
        assert_eq!(terminal["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(terminal["message"]["tool_calls"], terminal["tool_calls"]);
        assert_eq!(terminal["tool_calls"][0]["arguments"], json!({"id":42}));
        assert_eq!(terminal["tool_calls"][1]["arguments"], json!({"id":43}));
        assert_eq!(terminal["usages"][0]["node"]["kind"], "builtin.llm");
        if stream {
            let deltas = generated
                .iter()
                .filter_map(|output| output.get("tool_delta"))
                .collect::<Vec<_>>();
            assert_eq!(deltas.len(), 2);
            assert!(
                generated
                    .iter()
                    .all(|output| output.get("text_delta").is_none())
            );
            for call in terminal["tool_calls"].as_array().unwrap() {
                assert!(deltas.iter().any(|delta| delta["call"] == *call));
            }
        }
        assert_eq!(server.requests().len(), 2);
        assert_eq!(
            server.requests()[0].body["stream"]
                .as_bool()
                .unwrap_or(false),
            stream
        );

        let results = json!([
            {"tool_call_id":terminal["tool_calls"][1]["id"],"content":"{\"id\":43,\"available\":true}"},
            {"tool_call_id":terminal["tool_calls"][0]["id"],"content":"{\"id\":42,\"available\":true}"}
        ]);
        let continuation = json!({"params.messages":[
            inputs["params.messages"][0], terminal["message"]
        ],"params.tool_results":results});
        let mut memory = run_memory(&definition, &continuation);
        let mut generated = run(&executable, &continuation);
        for outputs in [&mut memory, &mut generated] {
            outputs.iter_mut().for_each(stabilize);
            outputs.sort_by_key(Value::to_string);
        }
        assert_eq!(memory, generated);
        let completed = generated
            .iter()
            .find(|output| output.get("outcome").is_some())
            .unwrap();
        assert_eq!(completed["outcome"], "completed");
        assert_eq!(completed["text"], "Both items are available");
        assert_eq!(completed["tool_calls"], json!([]));
        assert_eq!(completed["message"]["content"], "Both items are available");
        assert!(
            generated
                .iter()
                .all(|output| output.get("tool_delta").is_none())
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 4);
        for request in &requests[2..] {
            let sent = request.body["messages"].as_array().unwrap();
            assert_eq!(sent.len(), 3);
            assert_eq!(sent[0], inputs["params.messages"][0]);
            assert_eq!(sent[1]["role"], "assistant");
            assert!(sent[1].get("tool_calls").is_none());
            let assistant_text = sent[1]["content"].as_str().unwrap();
            for call in calls.as_array().unwrap() {
                assert!(
                    assistant_text.contains(call["function"]["name"].as_str().unwrap()),
                    "{assistant_text}"
                );
            }
            assert_eq!(sent[2]["role"], "user");
            let tool_parts = sent[2]["content"].as_array().unwrap();
            let expected_results = results.as_array().unwrap();
            assert_eq!(tool_parts.len(), expected_results.len());
            for (part, result) in tool_parts.iter().zip(expected_results) {
                let text = part["text"].as_str().unwrap();
                let expected = result["content"].as_str().unwrap();
                assert!(text.contains(expected), "{text:?} missing {expected:?}");
            }
        }
    }
}

#[test]
fn llm_stream_tasks_and_skips_preserve_existing_execution_contracts() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("prompts.txt");
    fs::write(&input, "first\nsecond\n").unwrap();
    let server = Server::start(vec![Reply::text("reply"); 4]);
    let mut value = json!({
        "version": "2026-10-03", "execution": {"limits": {"workers": 1, "max_pending_messages": 2}},
        "dependencies": dependencies(),
        "nodes": [{"id":"read","kind":"builtin.readline"}, {"id":"request","kind":"builtin.code","config":{"language":"cel","inputs":{"prompt":"string"},"code":{"messages":"[{'role':'user','content':prompt}]"}}, "inputs":{"prompt":{"$ref":"read.line"}}}, {"id":"chat","kind":"builtin.llm", "inputs":{"messages":{"$ref":"request.messages"}}}],
        "outputs": [{"name":"text","node":"chat","port":"text"}, {"name":"message","node":"chat","port":"message","optional":true}]
    });
    configure(&mut value, &server);
    let inputs = json!({"read.path":input});
    let executable = compile(&value, root.path());
    assert!(server.requests().is_empty());
    let expected = run_memory(&value, &inputs);
    assert_eq!(run(&executable, &inputs), expected);
    assert_eq!(expected.len(), 2);
    assert_eq!(server.requests().len(), 4);

    let root = tempfile::tempdir().unwrap();
    let mut skipped = json!({
        "version": "2026-10-03", "dependencies": dependencies(),
        "nodes": [
            {"id": "enabled", "kind": "builtin.constant", "config": {"value": false}},
            {"id":"request","kind":"builtin.constant","config":{"value":[{"role":"user","content":"Hello"}]}},
            {"id": "gate", "kind": "builtin.if_else", "config": {"branches": [{"id": "go", "condition": {"source": {"output": "enabled.value", "path": ""}, "operator": "eq", "value": true}}]}},
            {"id": "chat", "kind": "builtin.llm", "inputs":{"messages":{"$ref":"request.value"}}}
        ],
        "edges": [{"from_node": "enabled", "from_output": "value", "to_node": "gate"}, {"from_node": "gate", "from_output": "go", "to_node": "chat"}],
        "outputs": [{"name": "text", "node": "chat", "port": "text", "optional": true}]
    });
    configure(&mut skipped, &server);
    let executable = compile(&skipped, root.path());
    assert_eq!(run_memory(&skipped, &json!({})), vec![json!({})]);
    assert_eq!(run(&executable, &json!({})), vec![json!({})]);
    assert_eq!(server.requests().len(), 4);
}

#[test]
fn composed_conversation_compiles_without_application_nodes() {
    let definition =
        WorkflowDefinition::from_json(include_str!("../../../examples/chat-title-flow.json"))
            .unwrap();
    let registry = NodeRegistry::from_inventory().unwrap();
    assert!(
        registry
            .iter()
            .all(|registration| !registration.kind.starts_with("mf_chat."))
    );
    let plan = compile_definition(&definition, &registry).unwrap();
    let manifest = plan.manifest(&registry).unwrap();
    let arguments = mf_runtime::resolve_workflow_inputs(
        &manifest.descriptor.input_schema,
        &arguments(&json!({
            "params.messages":[{"role":"user","content":"Hello"}],
            "params.api_key":"synthetic-key",
            "params.context":{"title":{"source":"provisional","revision":0,"attempted":false,"enabled":true}}
        })),
        |_| None,
    ).unwrap();
    manifest
        .descriptor
        .input_schema
        .validate(&arguments)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&arguments).unwrap()["params.messages"],
        json!([{"role":"user","content":"Hello"}])
    );
    instantiate_stream(&plan, &registry).unwrap();
}

#[test]
fn portal_user_agent_passes_through_nested_calls_and_discovery_nodes() {
    let default_ua = mfn_llm::default_user_agent();
    let models = json!([{"id": "example-model", "context_window": 32768}]);
    let server = Server::start_with_models(
        vec![Reply::text("one"), Reply::text("two"), Reply::text("three")],
        vec![Reply::models(models); 6],
    );
    let child = json!({
        "version": "2026-12-02",
        "portals": [
            {"name": "user_agent", "type": {"nullable": "string"}, "default": null}
        ],
        "nodes": [
            {
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "messages": {"type": {"list": "object"}, "secret": false},
                        "api_key": {"type": "string", "default": ""}
                    }
                }
            },
            {
                "id": "chat",
                "kind": "builtin.llm",
                "config": {
                    "model": "example-model",
                    "base_url": server.base_url,
                    "api_key": {"$ref": "params.api_key"},
                    "user_agent": {"$ref": "%portal.user_agent"}
                },
                "inputs": {"messages": {"$ref": "params.messages"}}
            },
            {
                "id": "info",
                "kind": "llm.model_info",
                "config": {
                    "model": "example-model",
                    "base_url": server.base_url,
                    "api_key": {"$ref": "params.api_key"},
                    "user_agent": {"$ref": "%portal.user_agent"}
                }
            },
            {
                "id": "list",
                "kind": "llm.list_models",
                "config": {
                    "base_url": server.base_url,
                    "api_key": {"$ref": "params.api_key"},
                    "user_agent": {"$ref": "%portal.user_agent"}
                }
            }
        ],
        "edges": [
            {"from_node": "params", "to_node": "info"},
            {"from_node": "params", "to_node": "list"},
            {"from_node": "%portal", "from_output": "user_agent", "to_node": "chat"},
            {"from_node": "%portal", "from_output": "user_agent", "to_node": "info"},
            {"from_node": "%portal", "from_output": "user_agent", "to_node": "list"}
        ],
        "outputs": [
            {"name": "text", "node": "chat", "port": "text"},
            {"name": "info_status", "node": "info", "port": "status"},
            {"name": "list_status", "node": "list", "port": "status"}
        ]
    });
    let parent: WorkflowDefinition = serde_json::from_value(json!({
        "version": "2026-11-28",
        "dependencies": dependencies(),
        "nodes": [
            {
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "messages": {"type": {"list": "object"}, "secret": false}
                    }
                }
            },
            {
                "id": "call",
                "kind": "workflow.call",
                "config": {"flow": "leaf", "body": child},
                "inputs": {"params.messages": {"$ref": "params.messages"}}
            }
        ],
        "outputs": [
            {"name": "text", "node": "call", "port": "text"},
            {"name": "info_status", "node": "call", "port": "info_status"},
            {"name": "list_status", "node": "call", "port": "list_status"}
        ]
    }))
    .unwrap();
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&parent, &registry).unwrap();
    assert_eq!(
        plan.manifest(&registry).unwrap().version,
        mf_runtime::WorkflowManifestVersion::V2026_12_02
    );
    let flow = instantiate_compiled(&plan, &registry).unwrap();

    for (portals, expected_text) in [
        (
            std::collections::BTreeMap::from([(
                "user_agent".into(),
                mf_runtime::ValueRef::from("portal-agent/3.0 (linux; x86_64)"),
            )]),
            "one",
        ),
        (std::collections::BTreeMap::new(), "two"),
        (
            std::collections::BTreeMap::from([("user_agent".into(), mf_runtime::ValueRef::null())]),
            "three",
        ),
    ] {
        let mut context = ExecutionContext::default();
        context.set_workflow_arguments(arguments(&json!({
            "params.messages": [{"role": "user", "content": "Hello"}]
        })));
        context.set_portals(portals);
        let outputs = flow.execute_in_context(&mut context).unwrap();
        assert_eq!(outputs["text"], json!(expected_text));
        assert_eq!(outputs["info_status"], json!("succeeded"));
        assert_eq!(outputs["list_status"], json!("succeeded"));
    }

    let chat_requests = server.requests();
    assert_eq!(chat_requests.len(), 3);
    assert_eq!(
        chat_requests[0].header("user-agent"),
        Some("portal-agent/3.0 (linux; x86_64)")
    );
    assert_eq!(
        chat_requests[1].header("user-agent"),
        Some(default_ua.as_str())
    );
    assert_eq!(
        chat_requests[2].header("user-agent"),
        Some(default_ua.as_str())
    );

    let model_requests = server.model_requests();
    assert_eq!(model_requests.len(), 6);
    assert_eq!(
        model_requests[0].header("user-agent"),
        Some("portal-agent/3.0 (linux; x86_64)")
    );
    assert_eq!(
        model_requests[1].header("user-agent"),
        Some("portal-agent/3.0 (linux; x86_64)")
    );
    for request in &model_requests[2..] {
        assert_eq!(request.header("user-agent"), Some(default_ua.as_str()));
    }
}
