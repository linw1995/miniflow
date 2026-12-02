#![cfg(any(target_os = "linux", target_os = "macos"))]

use mf_chat::{ChatHost, HostConfig, PreviewConsumer, PreviewDelta, WorkflowProfile};
use mf_runtime::WorkflowArguments;
use mfn_llm::test_support::{Reply, Server};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

// Linking the crate registers its shell node for the in-process compiler.
extern crate mfn_coding as _;

fn bash_calls() -> Reply {
    let mut reply = Reply::stream_text("");
    let mut body = String::new();
    for delta in [
        json!({"content":"Running the command"}),
        json!({"tool_calls":[{"index":0,"id":"bash-1","type":"function","function":{
            "name":"bash",
            "arguments":"{\"command\":\"printf one; sleep 0.6; printf two; sleep 0.6; printf three\"}"
        }}]}),
    ] {
        let chunk = json!({"id":"response","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    let finish = json!({"id":"response","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    body.push_str(&format!("data: {finish}\n\ndata: [DONE]\n\n"));
    reply.body = body;
    reply
}

#[test]
fn a_running_command_publishes_incremental_output_snapshots() {
    let server = Server::start(vec![bash_calls(), Reply::stream_text("Final answer")]);
    let root = tempfile::tempdir().unwrap();
    let profile = WorkflowProfile::from_path(
        "coding",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-coding-flow.json"),
        WorkflowArguments::try_from(json!({
            "params.model": "fixture",
            "params.base_url": server.base_url,
            "params.api_key": "synthetic-private-key",
            "params.workspace_root": root.path().to_str().unwrap(),
            "params.load_instructions": false,
        }))
        .unwrap(),
    )
    .unwrap();
    let host = ChatHost::open(root.path().join("chat.sqlite"), HostConfig::new(profile)).unwrap();
    let session = host
        .database()
        .create_session("coding", None, Some("Bash previews".into()))
        .unwrap();
    let outputs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&outputs);
    let consumer = PreviewConsumer::new(move |event, _| {
        if let PreviewDelta::ToolOutput { delta } = event.delta {
            sink.lock().unwrap().push(delta.value);
        }
        Ok(())
    });
    let job = host
        .submit_with_preview(&session.id, "Run a command", consumer)
        .unwrap();
    job.join().unwrap();
    let outputs = outputs.lock().unwrap();
    assert!(
        outputs.len() >= 3,
        "a command running for 1.2s must publish several snapshots, got {outputs:?}"
    );
    assert!(
        outputs[0].contains("one") && !outputs[0].contains("three"),
        "first snapshot must arrive before the command finishes: {:?}",
        outputs[0]
    );
    let last = outputs.last().unwrap();
    assert!(last.contains("three"), "final snapshot: {last}");
    assert!(
        outputs.windows(2).any(|pair| pair[0] != pair[1]),
        "snapshots must replace each other as output arrives: {outputs:?}"
    );
}
