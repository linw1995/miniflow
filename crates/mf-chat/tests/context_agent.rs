use mf_chat::{ChatDatabase, ChatHost, HostConfig, MessageUpdate, WorkflowProfile};
use mf_runtime::WorkflowArguments;
use mfn_llm::test_support::{Reply, Server, messages};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn held(mut reply: Reply) -> (Reply, Arc<AtomicBool>) {
    let release = Arc::new(AtomicBool::new(false));
    let (first, rest) = reply.body.as_bytes().split_at(1);
    reply.fragments = Some(vec![first.to_vec(), rest.to_vec()]);
    reply.release_after_prefix = Some(release.clone());
    (reply, release)
}

fn overflow_reply() -> Reply {
    let mut reply = Reply::json(
        json!({"error":{"code":"context_length_exceeded", "message":"input too long"}}),
    );
    reply.status = 400;
    reply
}

fn tool_call(id: &str, operation: &str, left: f64, right: f64) -> Reply {
    metered_tool_call(id, operation, left, right, 3)
}

fn metered_tool_call(id: &str, operation: &str, left: f64, right: f64, total: u64) -> Reply {
    let mut reply = Reply::stream_text("");
    let arguments = json!({"operation":operation,"left":left,"right":right}).to_string();
    let chunk = json!({"id":"response","object":"chat.completion.chunk","created":0,"model":"fixture-model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"calculator","arguments":arguments}}]},"finish_reason":null}]});
    let finish = json!({"id":"response","object":"chat.completion.chunk","created":0,"model":"fixture-model","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":total - 1,"completion_tokens":1,"total_tokens":total}});
    reply.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
    reply
}

fn budget_host(
    path: &Path,
    main: &Server,
    summary: &Server,
    background: i64,
    keep: i64,
) -> (ChatHost, String) {
    let mut source: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/chat-calculator-flow.json")).unwrap();
    // Only the round's model call uses the gated main endpoint. The native summary
    // Flow uses the supplied provider parameters and can run concurrently.
    let mut agent =
        serde_json::to_value(mf_chat::flows::agent::agent_definition().unwrap()).unwrap();
    let repeat = agent["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|n| n["id"] == "repeat")
        .unwrap();
    let turn = repeat["config"]["body"]["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|n| n["id"] == "turn")
        .unwrap();
    turn["inputs"]["params.base_url"] = json!({"$ref":"endpoint.value"});
    repeat["config"]["body"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"endpoint","kind":"builtin.constant","config":{"value":main.base_url}}));
    source["flows"]["agent"] = json!({"path":"agent-body.json"});
    std::fs::write(path.with_file_name("agent-body.json"), agent.to_string()).unwrap();
    let calculator = source["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|n| n["id"] == "calculator")
        .unwrap();
    calculator["config"]["value"] = json!({"path":"calculator.json"});
    let dir = path.parent().unwrap();
    std::fs::write(
        dir.join("calculator.json"),
        include_str!("../../../examples/agent-calculator/calculator.json"),
    )
    .unwrap();
    let flow = dir.join("agent.json");
    std::fs::write(&flow, source.to_string()).unwrap();
    let profile = WorkflowProfile::from_path(
        "agent",
        flow,
        WorkflowArguments::try_from(json!({
            "params.model":"fixture-model", "params.base_url":summary.base_url,
            "params.api_key":"synthetic-key"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_titles = false;
    config.automatic_compaction.context_window = Some(200);
    config.automatic_compaction.reserve_tokens = 20;
    config.automatic_compaction.background_tokens = background;
    config.automatic_compaction.keep_recent_tokens = keep;
    let host = ChatHost::open(path, config).unwrap();
    let id = host
        .database()
        .create_session("agent", None, Some("Manual".into()))
        .unwrap()
        .id;
    (host, id)
}

fn host(path: &Path, server: &Server, compact: bool) -> ChatHost {
    let profile = WorkflowProfile::from_path("context", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-context-flow.json"), WorkflowArguments::try_from(json!({
        "params.model":"fixture-model","params.base_url":server.base_url,"params.api_key":"synthetic-key","params.compact":compact
    })).unwrap()).unwrap();
    ChatHost::open(path, HostConfig::new(profile)).unwrap()
}

#[test]
fn agent_hard_boundary_compacts_before_the_next_model_request_without_losing_the_tool_audit() {
    let main = Server::start(vec![
        metered_tool_call("addition", "add", 2.0, 3.0, 190),
        Reply::stream_text("Five"),
    ]);
    let summary = Server::start(vec![Reply::text("The calculator returned five.")]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 0, 0);
    let completion = host.submit(&id, "Calculate a sum").unwrap().join().unwrap();
    let model_input = messages(&main.requests()[1]);
    assert_eq!(model_input.len(), 1);
    assert!(
        model_input[0]["content"]
            .as_str()
            .unwrap()
            .contains("calculator returned five")
    );
    assert_eq!(summary.requests().len(), 1);
    assert_eq!(completion.result.usages.len(), 3);
    assert_eq!(completion.result.display_messages().len(), 3);
    assert!(matches!(
        &completion.result.display_messages()[1],
        mf_chat::ChatMessage::ToolResult { .. }
    ));
    let stored = host.database().model_context(&id).unwrap();
    assert_eq!(stored.messages.len(), 2);
    assert!(
        matches!(&stored.messages[1], mf_chat::ChatMessage::Assistant { content, .. } if content == "Five")
    );
}

#[test]
fn soft_summary_does_not_block_tool_rounds_and_only_replaces_its_own_prefix() {
    let main = Server::start(vec![
        tool_call("addition", "add", 2.0, 3.0),
        Reply::stream_text("Five"),
    ]);
    let (slow, release) = held(Reply::text("Original request checkpoint"));
    let summary = Server::start(vec![slow]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 150, 0);
    let prompt = "Calculate a sum. ".repeat(12);
    let mut job = host.submit(&id, &prompt).unwrap();
    summary.wait_for_requests(1);
    main.wait_for_requests(2);
    assert!(!job.poll());
    assert_eq!(host.database().model_context(&id).unwrap().revision, 0);
    assert!(
        main.requests()[1].body["messages"][0]
            .to_string()
            .contains(&prompt)
    );
    release.store(true, Ordering::Release);
    let completion = job.join().unwrap();
    assert_eq!(completion.result.usages.len(), 3);
    assert_eq!(summary.requests().len(), 1);
    let stored = host.database().model_context(&id).unwrap();
    assert!(
        matches!(&stored.messages[0], mf_chat::ChatMessage::User { content, .. } if content.contains("Original request checkpoint"))
    );
    assert_eq!(&stored.messages[1..], completion.result.display_messages());
}

#[test]
fn a_pending_summary_preserves_the_later_tool_batch_and_steering_in_the_next_request() {
    let (tool, allow_tool) = held(metered_tool_call("addition", "add", 2.0, 3.0, 190));
    let main = Server::start(vec![tool, Reply::stream_text("Five")]);
    let (slow, allow_summary) = held(Reply::text("Find the sum."));
    let summary = Server::start(vec![slow]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 100, 0);
    let prompt = "Calculate the sum. ".repeat(24);
    let job = host.submit(&id, &prompt).unwrap();
    main.wait_for_requests(1);
    summary.wait_for_requests(1);
    job.steer("Include units").unwrap();
    allow_tool.store(true, Ordering::Release);
    allow_summary.store(true, Ordering::Release);
    let completion = job.join().unwrap();
    let request = &main.requests()[1].body["messages"];
    assert_eq!(request.as_array().unwrap().len(), 4);
    assert!(request[0]["content"].to_string().contains("Find the sum."));
    assert_eq!(request[1]["tool_calls"][0]["id"], "addition");
    assert_eq!(request[2]["tool_call_id"], "addition");
    assert_eq!(request[3]["role"], "user");
    assert!(request[3]["content"].to_string().contains("Include units"));
    assert_eq!(summary.requests().len(), 1);
    assert_eq!(
        &host.database().model_context(&id).unwrap().messages[1..],
        completion.result.display_messages()
    );
}

#[test]
fn cancelling_during_a_hard_boundary_does_not_send_the_request_or_publish_a_checkpoint() {
    let main = Server::start(vec![metered_tool_call("addition", "add", 2.0, 3.0, 190)]);
    let (slow, _hold) = held(Reply::text("Should not be installed"));
    let summary = Server::start(vec![slow]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 0, 0);
    let job = host.submit(&id, "Calculate a sum").unwrap();
    let invocation = job.invocation().clone();
    summary.wait_for_requests(1);
    job.cancel();
    assert!(job.join().is_err());
    assert_eq!(main.requests().len(), 1);
    assert_eq!(
        host.database().turn(&invocation.turn_id).unwrap().state,
        "cancelled"
    );
    assert_eq!(host.database().model_context(&id).unwrap().revision, 0);
}

#[test]
fn a_failed_boundary_summary_keeps_the_unmodified_request_and_records_its_usage_once() {
    let main = Server::start(vec![
        metered_tool_call("addition", "add", 2.0, 3.0, 190),
        Reply::stream_text("Five"),
    ]);
    let mut failure = Reply::json(json!({"error": {"message": "summary unavailable"}}));
    failure.status = 400;
    let summary = Server::start(vec![failure]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 0, 0);
    let completion = host.submit(&id, "Calculate a sum").unwrap().join().unwrap();
    assert!(matches!(
        completion.result.update,
        MessageUpdate::Append { .. }
    ));
    assert_eq!(
        main.requests()[1].body["messages"][2]["tool_call_id"],
        "addition"
    );
    assert_eq!(summary.requests().len(), 1);
    assert_eq!(completion.result.usages.len(), 3);
    assert!(completion.result.usages.iter().any(|u| u.error.is_some()
        && u.attribution.as_ref().and_then(|a| a.purpose.as_deref()) == Some("compaction")));
}

#[test]
fn overflow_without_a_compaction_policy_is_not_retried() {
    let server = Server::start(vec![
        Reply::stream_text("First answer"),
        overflow_reply(),
        Reply::stream_text("Second answer"),
    ]);
    let root = tempfile::tempdir().unwrap();
    let host = host(&root.path().join("chat.sqlite"), &server, false);
    let id = host
        .database()
        .create_session("context", None, Some("Manual".into()))
        .unwrap()
        .id;
    host.submit(&id, "First question").unwrap().join().unwrap();
    assert!(host.submit(&id, "Second question").unwrap().join().is_err());
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn overflow_after_a_failed_hard_summary_does_not_repeat_summary_or_tools() {
    let main = Server::start(vec![
        metered_tool_call("addition", "add", 2.0, 3.0, 190),
        overflow_reply(),
    ]);
    let summary = Server::start(vec![overflow_reply()]);
    let root = tempfile::tempdir().unwrap();
    let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 0, 0);
    let job = host.submit(&id, "Calculate a sum").unwrap();
    let call = job.invocation().call_id.clone();
    assert!(job.join().is_err());
    let saved = host
        .database()
        .call(&call)
        .unwrap()
        .terminal_result
        .unwrap();
    assert_eq!(saved.usages.len(), 3);
    assert_eq!(saved.display_messages().len(), 2);
    assert!(
        matches!(&saved.display_messages()[1], mf_chat::ChatMessage::ToolResult { tool_call_id, .. } if tool_call_id == "addition")
    );
    assert_eq!(main.requests().len(), 2);
    assert_eq!(summary.requests().len(), 1);
    assert_eq!(host.database().model_context(&id).unwrap().revision, 0);
}

#[test]
fn overflow_reuses_the_speculative_summary_and_never_resubmits_its_prefix() {
    for summarized in [true, false] {
        let main = Server::start(vec![overflow_reply(), Reply::stream_text("Five")]);
        let reply = if summarized {
            Reply::text("Pending checkpoint")
        } else {
            overflow_reply()
        };
        let (slow, release) = held(reply);
        let summary = Server::start(vec![slow]);
        let root = tempfile::tempdir().unwrap();
        let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 150, 0);
        let job = host.submit(&id, &"Calculate a sum. ".repeat(12)).unwrap();
        let call = job.invocation().call_id.clone();
        summary.wait_for_requests(1);
        main.wait_for_requests(1);
        release.store(true, Ordering::Release);
        assert_eq!(job.join().is_ok(), summarized);
        let saved = host
            .database()
            .call(&call)
            .unwrap()
            .terminal_result
            .unwrap();
        assert_eq!(summary.requests().len(), 1);
        assert_eq!(main.requests().len(), if summarized { 2 } else { 1 });
        assert_eq!(saved.usages.len(), main.requests().len() + 1);
        assert_eq!(
            host.database().model_context(&id).unwrap().revision,
            i64::from(summarized)
        );
        if summarized {
            assert!(
                messages(&main.requests()[1])[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("Pending checkpoint")
            );
        }
    }
}

#[test]
fn provider_context_overflow_retries_only_the_rejected_request_once() {
    for reject_again in [false, true] {
        let overflow = overflow_reply();
        let main = Server::start(vec![
            tool_call("addition", "add", 2.0, 3.0),
            overflow.clone(),
            if reject_again {
                overflow
            } else {
                Reply::stream_text("Five")
            },
        ]);
        let summary = Server::start(vec![Reply::text("The calculator returned five.")]);
        let root = tempfile::tempdir().unwrap();
        let (host, id) = budget_host(&root.path().join("chat.sqlite"), &main, &summary, 0, 0);
        let job = host.submit(&id, "Calculate a sum").unwrap();
        let call = job.invocation().call_id.clone();
        let outcome = job.join();
        assert_eq!(
            outcome.is_err(),
            reject_again,
            "{outcome:?}; model requests: {}, summary requests: {}",
            main.requests().len(),
            summary.requests().len()
        );
        assert_eq!(main.requests().len(), 3);
        assert_eq!(summary.requests().len(), 1);
        assert_eq!(
            host.database().model_context(&id).unwrap().revision,
            i64::from(!reject_again)
        );
        let result = host
            .database()
            .call(&call)
            .unwrap()
            .terminal_result
            .unwrap();
        assert_eq!(
            result
                .display_messages()
                .iter()
                .filter(|m| matches!(m, mf_chat::ChatMessage::ToolResult { .. }))
                .count(),
            1
        );
        assert_eq!(result.usages.len(), 4);
        assert!(
            messages(&main.requests()[2])[0]["content"]
                .as_str()
                .unwrap()
                .contains("calculator returned five")
        );
    }
}

#[test]
fn agent_compaction_keeps_old_and_current_tool_records_but_reopens_with_summary_only() {
    let server = Server::start(vec![
        tool_call("first", "add", 2.0, 3.0),
        Reply::stream_text("First answer: 5"),
        tool_call("second", "multiply", 3.0, 4.0),
        Reply::stream_text("Second answer: 12"),
        Reply::text("Summary only: the calculated values were 5 and 12"),
        Reply::stream_text("Third answer"),
    ]);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("chat.sqlite");
    let first = host(&path, &server, false);
    let id = first
        .database()
        .create_session(
            "context",
            Some("Original instructions".into()),
            Some("Manual name".into()),
        )
        .unwrap()
        .id;
    let completion = first.submit(&id, "First question").unwrap().join().unwrap();
    assert!(matches!(
        completion.result.update,
        MessageUpdate::Append { .. }
    ));
    assert_eq!(completion.result.display_messages().len(), 3);
    assert_eq!(completion.result.usages.len(), 2);
    first.close().unwrap();
    let second = host(&path, &server, true);
    let completion = second
        .submit(&id, "Second question")
        .unwrap()
        .join()
        .unwrap();
    assert!(matches!(
        completion.result.update,
        MessageUpdate::ReplaceContext { .. }
    ));
    assert_eq!(completion.result.display_messages().len(), 3);
    assert_eq!(completion.result.usages.len(), 3);
    assert_eq!(
        completion.result.usages[2]
            .attribution
            .as_ref()
            .unwrap()
            .purpose
            .as_deref(),
        Some("compaction")
    );
    let original = second
        .database()
        .messages(&id, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .map(|record| record.message)
        .collect::<Vec<_>>();
    assert_eq!(original.len(), 8);
    assert_eq!(
        original
            .iter()
            .filter(|message| message.role() == "tool")
            .map(|message| message.content())
            .collect::<Vec<_>>(),
        ["5.0", "12.0"]
    );
    assert_eq!(second.database().model_context(&id).unwrap().revision, 2);
    second.close().unwrap();
    let third = host(&path, &server, false);
    third.submit(&id, "Third question").unwrap().join().unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    let summary = requests[4].body["messages"].as_array().unwrap();
    assert!(
        summary
            .iter()
            .any(|message| message["tool_call_id"] == "first" && message["content"] == "5.0")
    );
    assert!(
        summary
            .iter()
            .any(|message| message["tool_call_id"] == "second" && message["content"] == "12.0")
    );
    assert_eq!(
        messages(&requests[5]),
        vec![
            json!({"role":"system","content":"Summary only: the calculated values were 5 and 12"}),
            json!({"role":"user","content":"Third question"})
        ]
    );
    let page = third.database().messages(&id, 50, None).unwrap();
    assert_eq!(
        page.messages[..8]
            .iter()
            .map(|record| &record.message)
            .collect::<Vec<_>>(),
        original.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        third
            .database()
            .usage(Default::default())
            .unwrap()
            .overall
            .attempted_calls,
        6
    );
    third.close().unwrap();
}

#[test]
fn failed_or_incomplete_summary_is_audited_without_publishing_or_retrying() {
    for incomplete in [false, true] {
        let summary = if incomplete {
            let mut reply = Reply::text("Incomplete summary");
            reply.body = reply.body.replace("\"stop\"", "\"length\"");
            reply
        } else {
            let mut reply = Reply::json(json!({"error":{"message":"Summary unavailable"}}));
            reply.status = 503;
            reply
        };
        let server = Server::start(vec![
            tool_call("current", "add", 2.0, 3.0),
            Reply::stream_text("Original display answer"),
            summary,
        ]);
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.sqlite");
        let host = host(&path, &server, true);
        let id = host
            .database()
            .create_session(
                "context",
                Some("Original instructions".into()),
                Some("Manual name".into()),
            )
            .unwrap()
            .id;
        let job = host.submit(&id, "Question").unwrap();
        let invocation = job.invocation().clone();
        assert!(job.join().is_err());
        let call = host.database().call(&invocation.call_id).unwrap();
        let result = call.terminal_result.unwrap();
        assert_eq!(result.status, "failed");
        assert_eq!(result.display_messages().len(), 3);
        assert_eq!(result.final_text(), Some("Original display answer"));
        assert_eq!(result.usages.len(), 3);
        assert!(
            matches!(result.update, MessageUpdate::ReplaceContext { ref context_messages, .. } if context_messages.is_empty())
        );
        assert_eq!(host.database().model_context(&id).unwrap().revision, 0);
        assert_eq!(
            host.database()
                .messages(&id, 50, None)
                .unwrap()
                .messages
                .len(),
            4
        );
        assert_eq!(server.requests().len(), 3);
        host.close().unwrap();
        let database = ChatDatabase::open(&path).unwrap();
        assert_eq!(database.model_context(&id).unwrap().messages.len(), 1);
        assert_eq!(
            database
                .usage(Default::default())
                .unwrap()
                .overall
                .attempted_calls,
            3
        );
    }
}
