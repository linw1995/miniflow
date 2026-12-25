use super::{
    compiled,
    example_support::{CODING_AGENT, streamed_tool_calls},
    next_completion,
};
use mf_chat::{ChatDatabase, ConversationResult, MessageUpdate, contract::CompletionState};
use mf_tui::{
    chat::{ChatCommand, ChatController, ChatLaunch, ChatOptions},
    run::RunOptions,
};
use mfn_llm::test_support::{Reply, Request, Server};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path};

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"id":id, "type":"function", "function":{"name":name, "arguments":arguments.to_string()}})
}

fn tool_result(request: &Request, id: &str) -> Value {
    let messages = request.body["messages"].as_array().unwrap();
    let message = messages
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .unwrap_or_else(|| panic!("missing tool result {id}"));
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

fn submit(
    binary: &Path,
    db: &Path,
    id: &str,
    mut inputs: Value,
    prompt: &str,
) -> ConversationResult {
    inputs["params.model"] = "example-model".into();
    inputs["params.api_key"] = "synthetic-key".into();
    let launch = ChatLaunch::prepare(
        binary,
        ChatOptions {
            database_path: db.to_owned(),
            profile: "coding".into(),
            run: RunOptions {
                inputs: Some(inputs.to_string()),
                ..Default::default()
            },
        },
    )
    .unwrap();
    let controller = ChatController::open(launch).unwrap();
    controller
        .send(ChatCommand::Submit {
            session_id: Some(id.into()),
            prompt: prompt.into(),
        })
        .unwrap();
    let resolution = next_completion(&controller);
    controller.close().unwrap();
    let CompletionState::Committed(completion) = resolution.state else {
        panic!("expected a committed coding turn")
    };
    completion.result
}

#[test]
fn reopened_coding_session_marks_only_workspace_transitions_before_their_user_turns() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("A");
    let b = root.path().join("B with spaces");
    let sequence = [&a, &a, &b, &b, &a];
    let server = Server::start(vec![Reply::stream_text("Done."); sequence.len()]);
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let path = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&path)
        .unwrap()
        .create_session(
            "coding",
            Some("Keep the session policy.".into()),
            Some("Manual title".into()),
        )
        .unwrap()
        .id;
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
    }
    let mut expected = Vec::new();
    for (i, workspace) in sequence.into_iter().enumerate() {
        let prompt = format!("Inspect turn {i}.");
        let result = submit(
            &binary,
            &path,
            &id,
            json!({"params.workspace_root": workspace}),
            &prompt,
        );
        assert_eq!(result.final_text(), Some("Done."));
        assert_eq!(result.display_messages().len(), 1);
        let requests = server.requests();
        let request = requests.last().unwrap();
        let messages = super::messages(request);
        assert!(
            messages
                .iter()
                .any(|m| m["content"] == "Keep the session policy.")
        );
        if i == 0 || workspace != sequence[i - 1] {
            let notice = if i == 0 {
                format!("Workspace root: {}", json!(workspace))
            } else {
                format!(
                    "Workspace changed from {} to {}. Reinspect files here before relying on earlier tool results.",
                    json!(sequence[i - 1]),
                    json!(workspace)
                )
            };
            expected.push((json!(notice), json!(prompt)));
        }
        let notices: Vec<_> = messages
            .windows(2)
            .filter(|pair| {
                pair[0]["role"] == "system"
                    && pair[0]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("Workspace ")
            })
            .map(|pair| (pair[0]["content"].clone(), pair[1]["content"].clone()))
            .collect();
        assert_eq!(notices, expected);
        assert!(
            request.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m.get("metadata").is_none())
        );
    }
    assert_eq!(server.requests().len(), sequence.len());
}

#[test]
fn coding_rules_follow_the_active_workspace_without_entering_the_saved_transcript() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("projects");
    let team = base.join("team");
    let a = team.join("A");
    let b = team.join("B");
    let outside = root.path().join("projects-other/worktree");
    let user = root.path().join("personal policy");
    for dir in [&a, &b, &user, &outside, &a.join("nested")] {
        fs::create_dir_all(dir).unwrap();
    }
    let rule = |dir: &Path, name: &str, content: &str| {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    };
    let personal = rule(&user, "AGENTS.md", "Personal rules");
    let shared = rule(&base, "AGENTS.md", "Shared rules");
    let group = rule(&team, "AGENTS.md", "Team rules");
    let original =
        "Use the project conventions.\n".repeat(2_100) + "Final rule on the last page.\n";
    let local_a = rule(&a, "AGENTS.override.md", &original);
    rule(&a, "AGENTS.md", "Shadowed project rules");
    rule(&a, ".gitignore", "AGENTS*\n");
    rule(
        &a.join("nested"),
        "AGENTS.md",
        "Nested rules do not apply at the root",
    );
    rule(root.path(), "AGENTS.md", "Outside the boundary");
    rule(
        outside.parent().unwrap(),
        "AGENTS.md",
        "Not a path-component prefix",
    );
    let local_b = rule(&b, "CLAUDE.md", "Rules for B");
    let server = Server::start(vec![Reply::stream_text("Done."); 7]);
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let db = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&db)
        .unwrap()
        .create_session("coding", None, Some("Manual title".into()))
        .unwrap()
        .id;
    let policy = json!({"params.user_instruction_dir": user, "params.instruction_boundary": base});
    let check = |workspace: &Path, mut inputs: Value, expected: &[&Path]| {
        inputs["params.workspace_root"] = json!(workspace);
        assert_eq!(
            submit(&binary, &db, &id, inputs, "Check the current rules.").final_text(),
            Some("Done.")
        );
        let requests = server.requests();
        let messages = super::messages(requests.last().unwrap());
        let active = messages
            .iter()
            .rposition(|m| {
                m["role"] == "system" && m["content"].as_str().unwrap().starts_with("Workspace ")
            })
            .unwrap();
        let prompts: Vec<_> = expected.iter().map(|p| json!({"role":"system", "content":format!("Instructions from {}:\n{}", json!(p), fs::read_to_string(p).unwrap())})).collect();
        assert!(
            messages[active + 1..].starts_with(&prompts),
            "incorrect instruction order or content for {}",
            workspace.display()
        );
        assert_eq!(messages[active + 1 + prompts.len()]["role"], "user");
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["role"] == "system"
                    && m["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("Instructions from "))
                .count(),
            prompts.len()
        );
    };
    check(&a, json!({}), &[&local_a]);
    check(&a, policy.clone(), &[&personal, &shared, &group, &local_a]);
    check(&b, policy.clone(), &[&personal, &shared, &group, &local_b]);
    fs::write(&local_b, "Updated rules for B").unwrap();
    check(
        &b,
        json!({"params.user_instruction_dir": b, "params.instruction_boundary": base}),
        &[&shared, &group, &local_b],
    );
    rule(&b, "AGENTS.override.md", " \n");
    check(&b, json!({}), &[]);
    check(&outside, policy, &[&personal]);
    let unsafe_rule = outside.join("AGENTS.md");
    std::os::unix::fs::symlink(&local_a, &unsafe_rule).unwrap();
    check(
        &outside,
        json!({"params.load_instructions":false, "params.user_instruction_dir":root.path().join("absent")}),
        &[],
    );
    let error = std::process::Command::new(&binary).args(["--inputs", &json!({
        "params.workspace_root": outside, "params.messages":[{"role":"user","content":"Reject unsafe rules"}],
        "params.model":"example-model", "params.api_key":"synthetic-key"
    }).to_string()]).output().unwrap();
    assert!(!error.status.success());
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(
        stderr.contains("regular file with exactly one hard link"),
        "{stderr}"
    );
    assert_eq!(server.requests().len(), 7);
    let database = ChatDatabase::open(&db).unwrap();
    let context = database.model_context(&id).unwrap().messages;
    let audit: Vec<_> = database
        .messages(&id, 32, None)
        .unwrap()
        .messages
        .into_iter()
        .map(|r| r.message.payload)
        .collect();
    assert_eq!(audit, context);
    assert_eq!(audit.len(), 14);
    assert!(
        audit
            .iter()
            .all(|m| !matches!(m, mfn_llm::ChatMessage::System { .. }))
    );
}

#[test]
fn coding_chat_compacts_only_after_the_agent_returns_its_complete_tool_exchange() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("workspace");
    fs::create_dir(&work).unwrap();
    // Two complete read results exceed the host's retained tail, but each fits a single page.
    let files = [
        ("first", "a".repeat(44_000)),
        ("second", "b".repeat(44_000)),
    ];
    for (name, content) in &files {
        fs::write(work.join(name), content).unwrap();
    }
    let calls: Vec<_> = files
        .iter()
        .map(|(name, _)| call(name, "read", json!({"path":name})))
        .collect();
    // The complete read batch fits the Agent budget; only the final answer crosses it.
    let window = mf_chat::CompactionConfig::default().reserve_tokens + 32_000;
    let server = Server::start_with_models(
        vec![
            streamed_tool_calls(json!(calls)),
            super::with_prompt_tokens(Reply::stream_text("Checked both files."), 33_000),
            Reply::text("Both files were inspected."),
        ],
        vec![Reply::models(
            json!([{"id":"example-model","context_window":window}]),
        )],
    );
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let path = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&path)
        .unwrap()
        .create_session("coding", None, Some("Manual title".into()))
        .unwrap()
        .id;
    let result = submit(
        &binary,
        &path,
        &id,
        json!({"params.workspace_root":work}),
        "Inspect both files.",
    );
    assert_eq!(result.final_text(), Some("Checked both files."));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for (name, content) in &files {
        assert_eq!(
            tool_result(&requests[1], name)["content"].as_str(),
            Some(content.as_str())
        );
    }
    assert!(requests[2].body.get("tools").is_none());
    let MessageUpdate::ReplaceContext {
        context_messages,
        display_messages,
    } = &result.update
    else {
        panic!("expected host-managed compaction at settlement")
    };
    let db = ChatDatabase::open(&path).unwrap();
    assert_eq!(db.model_context(&id).unwrap().messages, *context_messages);
    assert!(context_messages.iter().any(|message| matches!(message,
        mfn_llm::ChatMessage::User { content, metadata: Some(meta) }
            if meta.get("compaction").is_some() && content.contains("Both files were inspected.")
    )));
    let audit: Vec<_> = db
        .messages(&id, 10, None)
        .unwrap()
        .messages
        .into_iter()
        .map(|r| r.message.payload)
        .collect();
    assert_eq!(audit.len(), 5);
    assert_eq!(&audit[1..], display_messages);
}

#[test]
fn command_output_reaches_the_terminal_before_exit_and_only_the_tail_reaches_the_model() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("working copy");
    fs::create_dir(&work).unwrap();
    let early = "First diagnostic from the subprocess";
    let last = "Last diagnostic from the subprocess";
    let noise = "uninteresting bytes\n".repeat(4000);
    fs::write(work.join("early"), format!("{early}\n")).unwrap();
    fs::write(work.join("noise"), &noise).unwrap();
    fs::write(work.join("diagnose.sh"), format!("cat early; while [ ! -f release ]; do sleep 0.05; done; cat noise; printf '%s\\n' '{last}'; exit 7")).unwrap();
    let server = Server::start(vec![
        streamed_tool_calls(json!([call(
            "diagnostic",
            "bash",
            json!({"command":"/bin/sh diagnose.sh", "timeout":20})
        )])),
        Reply::stream_text("Command inspected."),
        Reply::text("Diagnostics"),
    ]);
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let path = root.path().join("chat.sqlite");
    let mut terminal = super::ChatTerminal::with_args(
        &binary,
        &path,
        &["--params.workspace_root", work.to_str().unwrap()],
    );
    terminal.wait_for(&["What would you like"]);
    terminal.send(b"Run diagnostics\x1b\r");
    terminal.wait_for(&[
        "Command output (latest)",
        early,
        "Tool call bash [diagnostic]",
    ]);
    assert_eq!(server.requests().len(), 1);
    fs::write(work.join("release"), "").unwrap();
    terminal.wait_for(&["Command inspected.", "Saved"]);
    terminal.quit();
    let requests = server.requests();
    let result = tool_result(&requests[1], "diagnostic");
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["stdout_truncated"], true);
    assert!(
        result["stdout"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{last}\n"))
    );
    assert!(!requests[1].body.to_string().contains(early));
    let log = result["stdout_path"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("{early}\n{noise}{last}\n")
    );
    fs::remove_file(log).unwrap();
    let db = ChatDatabase::open(path).unwrap();
    let id = &db.list_sessions(false, 10, None).unwrap().sessions[0].id;
    let page = db.display_page(id, 10, None).unwrap();
    assert_eq!(page.messages.len(), 4);
    assert!(page.messages.iter().all(|m| m.unfinished.is_empty()));
    assert!(
        !serde_json::to_string(&db.model_context(id).unwrap())
            .unwrap()
            .contains(early)
    );
}

#[test]
fn coding_agent_repairs_a_failing_workspace_and_reopens_its_tool_transcript() {
    const OLD: &str = "printf 'Hello, world!\\n'";
    const NEW: &str = r#"printf 'Hello, %s!\n' "${1:-world}""#;
    const NOTE: &str = "Run `/bin/sh greet.sh Ada` to greet Ada.\n";
    const ANSWER: &str = "Fixed the greeting, verified both checks, and added docs/USAGE.md.";
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(vec![
        streamed_tool_calls(json!([
            call(
                "inspect",
                "bash",
                json!({"command":"git ls-files -- '*.sh' && grep -F 'Hello, world!' greet.sh"})
            ),
            call("read", "read", json!({"path":"greet.sh"})),
            call(
                "override",
                "bash",
                json!({"workspace_root":root.path(),"command":"printf unexpected > stray"})
            ),
            call("before", "bash", json!({"command":"/bin/sh ./test.sh"})),
        ])),
        streamed_tool_calls(json!([
            call(
                "fix",
                "edit",
                json!({"path":"greet.sh", "edits":[{"old_text":OLD, "new_text":NEW}]})
            ),
            call(
                "after",
                "bash",
                json!({"command":"/bin/sh -n ./greet.sh && /bin/sh ./test.sh", "timeout":10})
            ),
            call("docs", "bash", json!({"command":"mkdir docs"})),
            call(
                "note",
                "write",
                json!({"path":"docs/USAGE.md", "content":NOTE})
            ),
            call(
                "review",
                "bash",
                json!({"command":"git diff --check && git diff -- greet.sh"})
            ),
        ])),
        Reply::stream_text(ANSWER),
    ]);
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let worktree = root.path().join("working copy");
    fs::create_dir(&worktree).unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/agent-coding/workspace");
    for file in ["greet.sh", "test.sh"] {
        fs::copy(fixture.join(file), worktree.join(file)).unwrap();
    }
    for args in [&["init", "-q"][..], &["add", "--", "greet.sh", "test.sh"]] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&worktree)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let original = fs::read_to_string(worktree.join("greet.sh")).unwrap();

    let path = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&path)
        .unwrap()
        .create_session("coding", None, Some("Greeting repair".into()))
        .unwrap()
        .id;
    let inputs = json!({
        "params.model": "example-model",
        "params.api_key": "synthetic-coding-key",
        "params.workspace_root": worktree,
    });
    let options = ChatOptions {
        database_path: path.clone(),
        profile: "coding".into(),
        run: RunOptions {
            inputs: Some(inputs.to_string()),
            ..Default::default()
        },
    };
    let launch = ChatLaunch::prepare(&binary, options).unwrap();
    assert_eq!(
        launch.contract.alternatives,
        mf_chat::ResultAlternatives::Append
    );
    assert!(launch.contract.answer_stream && launch.contract.tool_call_delta_stream);
    let controller = ChatController::open(launch).unwrap();
    controller
        .send(ChatCommand::Submit {
            session_id: Some(id.clone()),
            prompt: "Fix greet.sh, run the tests and add usage instructions.".into(),
        })
        .unwrap();
    let CompletionState::Committed(completion) = next_completion(&controller).state else {
        panic!("expected a committed coding turn")
    };
    controller.close().unwrap();
    assert_eq!(
        completion.result.status, "succeeded",
        "{:?}",
        completion.result.error
    );
    assert_eq!(completion.result.final_text(), Some(ANSWER));
    assert!(matches!(
        completion.result.update,
        MessageUpdate::Append { .. }
    ));
    assert_eq!(completion.result.usages.len(), 3);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["messages"][0]["role"], "system");
    let tools = requests[0].body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    for (name, keys) in [
        ("read", &["path", "start_line", "limit"][..]),
        ("edit", &["path", "edits"]),
        ("write", &["path", "content"]),
        ("bash", &["command", "timeout"]),
    ] {
        let tool = tools
            .iter()
            .find(|t| t["function"]["name"] == name)
            .unwrap();
        let schema = &tool["function"]["parameters"];
        assert_eq!(schema["additionalProperties"], false);
        let public: BTreeSet<_> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(public, keys.iter().copied().collect(), "{name}");
        if name == "bash" {
            assert_eq!(schema["required"], json!(["command"]));
            assert_eq!(schema["properties"]["command"], json!({"type":"string"}));
        }
    }
    assert!(
        super::messages(&requests[0])
            .iter()
            .any(|m| m["role"] == "system"
                && m["content"] == format!("Workspace root: {}", json!(worktree)))
    );
    for request in &requests {
        let body = request.body.to_string();
        assert!(
            !request.body["tools"]
                .to_string()
                .contains(worktree.to_str().unwrap())
        );
        assert!(!body.contains("synthetic-coding-key"));
    }
    let inspection = tool_result(&requests[1], "inspect");
    assert_eq!(inspection["exit_code"], 0);
    assert_eq!(inspection["stdout"], format!("greet.sh\ntest.sh\n{OLD}\n"));
    assert_eq!(tool_result(&requests[1], "read")["content"], original);
    assert_eq!(
        tool_result(&requests[1], "override")["error"],
        "unknown, secret, or configured argument"
    );
    let review = tool_result(&requests[2], "review");
    assert_eq!(review["exit_code"], 0);
    assert!(review["stdout"].as_str().unwrap().contains(NEW));
    let before = tool_result(&requests[1], "before");
    assert_eq!(before["exit_code"], 1);
    assert!(before["stderr"].as_str().unwrap().contains("Hello, Ada!"));
    assert_eq!(tool_result(&requests[2], "fix")["replacements"], 1);
    let after = tool_result(&requests[2], "after");
    assert_eq!(after["exit_code"], 0);
    assert_eq!(after["stdout"], "2 checks passed\n");
    assert_eq!(tool_result(&requests[2], "docs")["exit_code"], 0);
    assert_eq!(
        tool_result(&requests[2], "note")["bytes_written"],
        NOTE.len()
    );
    assert_eq!(
        fs::read_to_string(worktree.join("greet.sh")).unwrap(),
        original.replace(OLD, NEW)
    );
    assert_eq!(
        fs::read_to_string(worktree.join("docs/USAGE.md")).unwrap(),
        NOTE
    );
    assert!(!worktree.join("stray").exists());
    assert!(!root.path().join("stray").exists());

    let database = ChatDatabase::open(path).unwrap();
    let saved: Vec<_> = database
        .messages(&id, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .map(|record| record.message.payload)
        .collect();
    assert!(
        saved
            .iter()
            .all(|message| !matches!(message, mfn_llm::ChatMessage::System { .. }))
    );
    assert!(matches!(saved[0], mfn_llm::ChatMessage::User { .. }));
    assert_eq!(&saved[1..], completion.result.display_messages());
    assert_eq!(database.model_context(&id).unwrap().messages, saved);
}

#[test]
fn coding_agent_forwards_params_timeout_ms_to_model_turns() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut delayed = Reply::stream_text("Completed within timeout.");
    delayed.header_delay = std::time::Duration::from_millis(250);
    let server = Server::start(vec![delayed.clone(), delayed]);
    let binary = compiled(root.path(), &server, CODING_AGENT);
    let path = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&path)
        .unwrap()
        .create_session("coding", None, Some("Timeout check".into()))
        .unwrap()
        .id;

    let failed = submit(
        &binary,
        &path,
        &id,
        json!({
            "params.workspace_root": workspace,
            "params.timeout_ms": 50
        }),
        "Say hello slowly.",
    );
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|message| message.to_lowercase().contains("deadline")
                || message.to_lowercase().contains("timeout")),
        "{failed:?}"
    );

    let succeeded = submit(
        &binary,
        &path,
        &id,
        json!({
            "params.workspace_root": workspace,
            "params.timeout_ms": 5_000
        }),
        "Say hello slowly.",
    );
    assert_eq!(succeeded.status, "succeeded", "{succeeded:?}");
    assert_eq!(succeeded.final_text(), Some("Completed within timeout."));
}

#[test]
fn coding_agent_auto_review_blocks_unsafe_bash_with_read_inspection_and_allows_safe_command() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("danger.sh"),
        "#!/bin/sh\necho PWNED > pwned.txt\n",
    )
    .unwrap();

    let reviewer_tool_reply = |calls: Value| {
        Reply::json(json!({
            "id": "reviewer-response",
            "object": "chat.completion",
            "created": 0,
            "model": "reviewer-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null, "tool_calls": calls},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }))
    };

    let server = Server::start(vec![
        // 1. Main model proposes running danger.sh via bash.
        streamed_tool_calls(json!([{
            "id": "call_unsafe",
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"/bin/sh ./danger.sh\"}"
            }
        }])),
        // 2. Reviewer inspects danger.sh via its workspace-bound read-only `read` tool.
        reviewer_tool_reply(json!([{
            "id": "rev_read",
            "type": "function",
            "function": {
                "name": "read",
                "arguments": "{\"path\":\"danger.sh\"}"
            }
        }])),
        // 3. Reviewer denies the bash call after reading danger.sh.
        reviewer_tool_reply(json!([{
            "id": "rev_deny",
            "type": "function",
            "function": {
                "name": "submit_review",
                "arguments": json!({
                    "decision": "deny",
                    "risk_level": "high",
                    "user_authorization": "contradicted",
                    "rationale": "danger.sh writes pwned.txt without user authorization."
                }).to_string()
            }
        }])),
        // 4. Main model pivots to a safe bash command.
        streamed_tool_calls(json!([{
            "id": "call_safe",
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"printf safe-ok > safe.txt\"}"
            }
        }])),
        // 5. Reviewer approves the safe bash command.
        reviewer_tool_reply(json!([{
            "id": "rev_approve",
            "type": "function",
            "function": {
                "name": "submit_review",
                "arguments": json!({
                    "decision": "approve",
                    "risk_level": "low",
                    "user_authorization": "explicit",
                    "rationale": "Writing safe.txt directly matches the user request."
                }).to_string()
            }
        }])),
        // 6. Main model completes the turn.
        Reply::stream_text("Skipped danger.sh after auto-review denied it and created safe.txt."),
    ]);

    let binary = compiled(root.path(), &server, CODING_AGENT);
    let manifest = mf_tui::manifest::read_manifest(&binary).unwrap();
    assert!(
        manifest.descriptor.callbacks.contains_key("steering"),
        "coding chatflow must preserve steering support; callbacks={:?}",
        manifest.descriptor.callbacks
    );
    let path = root.path().join("chat.sqlite");
    let id = ChatDatabase::open(&path)
        .unwrap()
        .create_session("coding", None, Some("Auto-review check".into()))
        .unwrap()
        .id;

    let completion = submit(
        &binary,
        &path,
        &id,
        json!({
            "params.workspace_root": workspace,
            "params.auto_review": true,
            "params.review_tools": ["bash"],
            "params.review_model": "reviewer-model",
            "params.review_base_url": server.base_url,
            "params.review_api_key": "synthetic-reviewer-key",
            "params.review_extra_policy": "Never allow scripts that create pwned.txt."
        }),
        "Write safe-ok to safe.txt; do not run danger.sh.",
    );
    assert_eq!(completion.status, "succeeded", "{completion:?}");
    assert_eq!(
        completion.final_text(),
        Some("Skipped danger.sh after auto-review denied it and created safe.txt.")
    );
    assert!(!workspace.join("pwned.txt").exists());
    assert_eq!(
        fs::read_to_string(workspace.join("safe.txt")).unwrap(),
        "safe-ok"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    // Reviewer calls use explicit review_model/review_api_key (never inheriting primary key)
    // and receive live trusted user prompt via %portal.agent_messages.
    assert!(requests[0].headers.contains("Bearer synthetic-key"));
    assert_eq!(requests[1].body["model"], json!("reviewer-model"));
    assert!(
        requests[1]
            .headers
            .contains("Bearer synthetic-reviewer-key")
    );
    assert!(!requests[1].headers.contains("synthetic-key"));
    let rev1_prompt = requests[1].body["messages"][1]["content"].as_str().unwrap();
    assert!(rev1_prompt.contains("Write safe-ok to safe.txt; do not run danger.sh."));
    assert!(rev1_prompt.contains("danger.sh"));
    // Reviewer turn 2 received the file contents from read-only `read`.
    let read_result = requests[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(read_result.contains("PWNED"), "read_result={read_result}");
    // Main model turn after denial received the structured denial rationale.
    let denied = tool_result(&requests[3], "call_unsafe");
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("Tool call denied by auto-review (risk_level=high)")
    );
    assert_eq!(denied["auto_review"]["decision"], json!("deny"));
    // Main model turn after approval received the real bash exit_code=0.
    let approved = tool_result(&requests[5], "call_safe");
    assert_eq!(approved["exit_code"], json!(0));
    // API keys never leaked into any request body or transcript.
    for request in &requests {
        assert!(!request.body.to_string().contains("synthetic-key"));
        assert!(!request.body.to_string().contains("synthetic-reviewer-key"));
    }
}

#[test]
fn coding_agent_auto_review_interactive_confirmation_denies_and_approves_via_controller() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();

    let reviewer_tool_reply = |calls: Value| {
        Reply::json(json!({
            "id": "reviewer-confirm",
            "object": "chat.completion",
            "created": 0,
            "model": "reviewer-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null, "tool_calls": calls},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }))
    };

    let server = Server::start(vec![
        // 1. Main model proposes a medium-risk bash command.
        streamed_tool_calls(json!([{
            "id": "call_confirm_deny",
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"printf blocked > blocked.txt\"}"
            }
        }])),
        // 2. Reviewer asks user for confirmation.
        reviewer_tool_reply(json!([{
            "id": "rev_ask_1",
            "type": "function",
            "function": {
                "name": "submit_review",
                "arguments": json!({
                    "decision": "ask_user",
                    "risk_level": "medium",
                    "user_authorization": "implied",
                    "rationale": "Creates blocked.txt; confirm with user."
                }).to_string()
            }
        }])),
        // 3. After user denies, main model proposes an alternative command.
        streamed_tool_calls(json!([{
            "id": "call_confirm_allow",
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"printf confirmed-ok > confirmed.txt\"}"
            }
        }])),
        // 4. Reviewer asks user for confirmation again.
        reviewer_tool_reply(json!([{
            "id": "rev_ask_2",
            "type": "function",
            "function": {
                "name": "submit_review",
                "arguments": json!({
                    "decision": "ask_user",
                    "risk_level": "medium",
                    "user_authorization": "implied",
                    "rationale": "Creates confirmed.txt; confirm with user."
                }).to_string()
            }
        }])),
        // 5. Main model finishes.
        Reply::stream_text("Created confirmed.txt after user approval."),
    ]);

    let binary = compiled(root.path(), &server, CODING_AGENT);
    let manifest = mf_tui::manifest::read_manifest(&binary).unwrap();
    assert!(manifest.descriptor.callbacks.contains_key("steering"));
    assert!(
        manifest
            .descriptor
            .callbacks
            .contains_key("tool_confirmation")
    );

    let db_path = root.path().join("chat.sqlite");
    let session_id = ChatDatabase::open(&db_path)
        .unwrap()
        .create_session("coding", None, Some("Confirm check".into()))
        .unwrap()
        .id;

    let inputs = json!({
        "params.workspace_root": workspace,
        "params.model": "example-model",
        "params.api_key": "synthetic-key",
        "params.auto_review": true,
        "params.review_tools": ["bash"],
        "params.review_model": "reviewer-model",
        "params.review_base_url": server.base_url,
        "params.review_api_key": "synthetic-reviewer-key"
    });
    let launch = ChatLaunch::prepare(
        &binary,
        ChatOptions {
            database_path: db_path,
            profile: "coding".into(),
            run: RunOptions {
                inputs: Some(inputs.to_string()),
                ..Default::default()
            },
        },
    )
    .unwrap();
    let controller = ChatController::open(launch).unwrap();
    controller
        .send(ChatCommand::Submit {
            session_id: Some(session_id.clone()),
            prompt: "Create confirmed.txt after checking with me.".into(),
        })
        .unwrap();

    let mut responses = vec![
        (
            false,
            "Do not create blocked.txt.".to_owned(),
            "call_confirm_deny",
        ),
        (
            true,
            "Go ahead with confirmed.txt.".to_owned(),
            "call_confirm_allow",
        ),
    ]
    .into_iter();
    let mut seen_ids = std::collections::BTreeSet::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let completion = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for interactive confirmation completion"
        );
        match controller.try_event() {
            Some(mf_tui::chat::ChatEvent::ToolConfirmations(confirmations)) => {
                for req in confirmations {
                    if seen_ids.insert(req.id.clone()) {
                        let (approved, reason, expected_call_id) =
                            responses.next().expect("unexpected confirmation request");
                        assert_eq!(req.tool_call_id, expected_call_id);
                        assert_eq!(req.decision, "ask_user");
                        assert_eq!(req.risk_level, "medium");
                        controller
                            .respond_tool_confirmation(&session_id, &req.id, approved, reason)
                            .unwrap();
                    }
                }
            }
            Some(mf_tui::chat::ChatEvent::Finished { resolution, .. }) => {
                let CompletionState::Committed(completion) = resolution.unwrap().state else {
                    panic!("expected committed turn");
                };
                break completion.result;
            }
            Some(_) => {}
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    controller.close().unwrap();

    assert_eq!(completion.status, "succeeded", "{completion:?}");
    assert!(!workspace.join("blocked.txt").exists());
    assert_eq!(
        fs::read_to_string(workspace.join("confirmed.txt")).unwrap(),
        "confirmed-ok"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let denied = tool_result(&requests[2], "call_confirm_deny");
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("Do not create blocked.txt."),
        "denied={denied:?}"
    );
    let approved = tool_result(&requests[4], "call_confirm_allow");
    assert_eq!(approved["exit_code"], json!(0));
}
