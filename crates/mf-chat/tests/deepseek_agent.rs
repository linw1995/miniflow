#![cfg(unix)]

#[path = "common/standalone.rs"]
mod standalone;
#[path = "common/tool_values.rs"]
mod tool_values;

use mf_compiler::{
    NodeRegistry, RunnerOptions, WorkflowDefinition, compile_definition, instantiate_compiled,
};
use mf_runtime::WorkflowArguments;
use mfn_deepseek::test_support::{Reply, Server};
use serde_json::{Value, json};
use std::{collections::BTreeMap, process::Command, time::Duration};
use tool_values::{
    FlowTool, configured_agent, crates_dir, local_dependencies, select_local_sources,
};

fn web_agent(server: &Server, fetch_timeout_ms: u64) -> WorkflowDefinition {
    let mut tools = BTreeMap::new();
    for (name, argument, outputs) in [
        ("search", "query", vec!["results"]),
        ("fetch", "url", vec!["title", "content"]),
    ] {
        let mut body = json!({
            "version":"2026-10-28",
            "nodes":[
                {"id":"params","kind":"builtin.parameters","config":{"parameters":{
                    argument:{"type":"string","secret":false},
                    "base_url":{"type":"string","default":server.base_url},
                    "api_key":{"type":"string","default":"synthetic-tool-key"}
                }}},
                {"id":name,"kind":format!("builtin.deepseek.{name}"),"config":{
                    "base_url":{"$ref":"params.base_url"},
                    "api_key":{"$ref":"params.api_key"}
                },"inputs":{argument:{"$ref":format!("params.{argument}")}}}
            ],
            "outputs":outputs.into_iter().map(|port| json!({"name":port,"node":name,"port":port})).collect::<Vec<_>>()
        });
        if name == "fetch" {
            body["nodes"][1]["config"]["timeout_ms"] = fetch_timeout_ms.into();
        }
        tools.insert(
            name.into(),
            FlowTool {
                description: format!("Use DeepSeek {name}."),
                parameters: serde_json::from_value(
                    json!({argument:{"description":"The public request argument."}}),
                )
                .unwrap(),
                body: serde_json::from_value(body).unwrap(),
            },
        );
    }
    let mut agent = configured_agent(tools);
    agent.outputs.retain(|output| output.name != "answer");
    let mut value = serde_json::to_value(agent).unwrap();
    let mut dependencies = local_dependencies();
    dependencies["deepseek"] =
        json!({"package":"mfn-deepseek", "path":crates_dir().join("builtin-nodes/deepseek")});
    select_local_sources(&mut value, &dependencies);
    serde_json::from_value(value).unwrap()
}

fn model_tool_call(id: &str, name: &str, arguments: Value) -> mfn_llm::test_support::Reply {
    mfn_llm::test_support::Reply::json(json!({
        "id":"tool-response","object":"chat.completion","created":0,"model":"example-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{
            "id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}
        }]},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
    }))
}

#[test]
fn checked_fetch_failure_reaches_agent_and_explicit_alternate_source_without_private_bindings() {
    let mut missing = Reply::json(json!({"error":{"message":"synthetic-tool-key remote-secret"}}));
    missing.status = 404;
    check_fetch_failure_recovery(missing, 60_000, "HTTP 404 Not Found");
}

#[test]
fn fetch_request_timeout_reaches_agent_and_explicit_alternate_source() {
    let mut stalled = Reply::fetch("Unavailable", "remote-secret");
    stalled.body_delay = Duration::from_millis(1_500);
    check_fetch_failure_recovery(
        stalled,
        1_000,
        "DeepSeek fetch request timed out after 1000 ms",
    );
}

fn check_fetch_failure_recovery(failure: Reply, fetch_timeout_ms: u64, expected_error: &str) {
    let results = json!([{
        "rerank_score":2.4,"title":"Release","url":"https://example.com/missing",
        "snippet":"Snippet","summary":"Summary","content":"Content","site_name":null,
        "site_icon":null,"date":null,"authority":3
    },{
        "rerank_score":2.0,"title":"Alternate","url":"https://example.com/alternate",
        "snippet":"Snippet","summary":"Summary","content":"Content","site_name":null,
        "site_icon":null,"date":null,"authority":3
    }]);
    let attempt = [
        Reply::search(results),
        failure,
        Reply::fetch("Alternate", "# Markdown"),
    ];
    let server = Server::start(attempt.iter().cloned().cycle().take(6).collect());
    let model = mfn_llm::test_support::Server::start(
        (0..2)
            .flat_map(|_| {
                [
                    model_tool_call("search", "search", json!({"query":"Release sources"})),
                    model_tool_call(
                        "missing",
                        "fetch",
                        json!({"url":"https://example.com/missing"}),
                    ),
                    model_tool_call(
                        "alternate",
                        "fetch",
                        json!({"url":"https://example.com/alternate"}),
                    ),
                    mfn_llm::test_support::Reply::text("Answer from the alternate source"),
                ]
            })
            .collect(),
    );
    let definition = web_agent(&server, fetch_timeout_ms);
    let root = tempfile::tempdir().unwrap();
    let executable = standalone::compile_source_free(
        &definition,
        root.path(),
        RunnerOptions { telemetry: false },
    );
    assert!(server.requests().is_empty());
    assert!(model.requests().is_empty());
    let inputs = json!({
        "params.messages":[{"role":"user","content":"Find a readable release source."}],
        "params.model":"example-model", "params.base_url":model.base_url,
        "params.api_key":"synthetic-model-key"
    });
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let memory = instantiate_compiled(&plan, &registry)
        .unwrap()
        .execute_with_inputs(WorkflowArguments::try_from(inputs.clone()).unwrap())
        .unwrap();
    let memory = serde_json::to_value(memory).unwrap();
    let result = Command::new(&executable)
        .current_dir(root.path())
        .args(["--inputs", &inputs.to_string()])
        .env_clear()
        .env("PATH", "")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let standalone = serde_json::from_slice(&result.stdout).unwrap();
    for output in [memory, standalone] {
        assert_eq!(output["status"], "succeeded", "{output}");
        assert_eq!(output["text"], "Answer from the alternate source");
        assert_eq!(output["usages"].as_array().unwrap().len(), 4);
        let messages = &output["messages"];
        let transcript: Vec<mfn_llm::ChatMessage> =
            serde_json::from_value(messages.clone()).unwrap();
        mfn_llm::validate_transcript(&transcript, mfn_llm::TranscriptMode::Complete).unwrap();
        assert_eq!(transcript.len(), 7);
        assert_eq!(messages[3]["tool_call_id"], "missing");
        let failed: Value = serde_json::from_str(messages[3]["content"].as_str().unwrap()).unwrap();
        assert!(failed["error"].as_str().unwrap().contains(expected_error));
        assert_eq!(messages[5]["tool_call_id"], "alternate");
        assert_eq!(
            serde_json::from_str::<Value>(messages[5]["content"].as_str().unwrap()).unwrap(),
            json!({"title":"Alternate","content":"# Markdown"})
        );
        assert!(!output.to_string().contains("synthetic-tool-key"));
        assert!(!output.to_string().contains("remote-secret"));
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 8);
    for round in requests.as_chunks::<4>().0 {
        assert!(
            round[2].body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "tool"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains(expected_error))
                })
        );
        for request in round {
            let body = request.body.to_string();
            for private in [
                "synthetic-tool-key",
                "synthetic-model-key",
                "remote-secret",
                &server.base_url,
            ] {
                assert!(!body.contains(private), "{body}");
            }
            assert!(request.headers.contains("Bearer synthetic-model-key"));
            for tool in request.body["tools"].as_array().unwrap() {
                let expected = if tool["function"]["name"] == "fetch" {
                    json!(["url"])
                } else {
                    json!(["query"])
                };
                let properties = tool["function"]["parameters"]["properties"]
                    .as_object()
                    .unwrap();
                assert_eq!(json!(properties.keys().collect::<Vec<_>>()), expected);
            }
        }
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    for round in requests.as_chunks::<3>().0 {
        assert!(
            round[0]
                .headers
                .starts_with("POST /prefix/v1/tools/search ")
        );
        assert_eq!(round[1].body, json!({"url":"https://example.com/missing"}));
        assert_eq!(
            round[2].body,
            json!({"url":"https://example.com/alternate"})
        );
        for request in round {
            assert!(request.headers.contains("Bearer synthetic-tool-key"));
        }
    }
}
