use mf_chat::{
    AgentCallFrame, CallEventCollector, CallPurpose, CallTiming, CallUsage, ChatDatabase,
    ChatError, ChatHost, ChatMessage, ConversationBackend, ConversationInputs, ConversationResult,
    HostConfig, Invocation, ModelIdentity, PreviewDelta, SubAgentEvent, SubAgentEventEnvelope,
    SubAgentMessageCommitted, SubAgentRunFinished, SubAgentRunStarted, SubAgentUsageRecorded,
    TextDelta, ToolCallDelta, ToolExecutionMetrics, ToolOutputContext, ToolOutputUpdate,
    UsageAttribution, UsageNode, UsageQuery, UsageScope, WorkflowProfile, context_tokens,
};
use mf_runtime::{ExecutionContext, ValueRef, WorkflowArguments};
use mf_telemetry::{
    event::{Event, LifecycleEvent, LoopPathEntry},
    events::EventRecord,
    identity::{RunId, WorkflowId},
    observation::LocalRecord,
};
use mfn_llm::test_support::{Reply, Server};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

struct MultiAgentBackend {
    seen_contexts: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
}

impl ConversationBackend for MultiAgentBackend {
    fn invoke(
        &self,
        _: &Invocation,
        input: ConversationInputs,
        _: &mut ExecutionContext,
        preview: Option<&mut dyn FnMut(PreviewDelta) -> Result<(), ChatError>>,
        _: Option<&mf_telemetry::observation::Observer>,
    ) -> Result<ConversationResult, ChatError> {
        self.seen_contexts
            .lock()
            .unwrap()
            .push(input.messages.clone());
        let is_first = self.seen_contexts.lock().unwrap().len() == 1;
        if is_first {
            let parent_frame = AgentCallFrame {
                model_call_id: "root-m1".into(),
                tool_call_id: "call-draft".into(),
                name: "spec_draft_agent".into(),
            };
            let child_frame = AgentCallFrame {
                model_call_id: "draft-m1".into(),
                tool_call_id: "call-verify".into(),
                name: "verify_spec_branch".into(),
            };
            if let Some(consume) = preview {
                // Depth 1: spec_draft_agent starts, streams, commits round 1 + tool call + usage.
                for env in [
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::RunStarted {
                            data: SubAgentRunStarted {
                                agent_name: "spec_draft_agent".into(),
                                model: Some("lean-model".into()),
                                started_at: Some(1_000),
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::Text {
                            delta: TextDelta {
                                model_call_id: "draft-m1".into(),
                                text: "Drafting Lean module...".into(),
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::Message {
                            data: SubAgentMessageCommitted {
                                message: serde_json::from_value(json!({
                                    "role": "assistant",
                                    "content": "Checking branch verification",
                                    "tool_calls": [{
                                        "id": "call-verify",
                                        "name": "verify_spec_branch",
                                        "arguments": {"spec_branch": "spec/demo"}
                                    }]
                                }))
                                .unwrap(),
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::Usage {
                            data: SubAgentUsageRecorded {
                                usage: CallUsage {
                                    attribution: Some(UsageAttribution {
                                        purpose: Some("conversation".into()),
                                        profile: None,
                                    }),
                                    started_at: Some(1_100),
                                    timing: Some(CallTiming {
                                        elapsed_us: 1_500_000,
                                        first_token_us: Some(250_000),
                                    }),
                                    call_id: "draft-m1".into(),
                                    node: None,
                                    model: "lean-model".into(),
                                    usage: Some(BTreeMap::from([
                                        ("input_tokens".into(), 1200),
                                        ("output_tokens".into(), 300),
                                        ("total_tokens".into(), 1500),
                                    ])),
                                    error: None,
                                },
                            },
                        },
                    },
                    // Depth 2: nested child sub-agent verify_spec_branch
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone(), child_frame.clone()],
                        event: SubAgentEvent::RunStarted {
                            data: SubAgentRunStarted {
                                agent_name: "verify_spec_branch".into(),
                                model: Some("judge-model".into()),
                                started_at: Some(2_000),
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone(), child_frame.clone()],
                        event: SubAgentEvent::Message {
                            data: SubAgentMessageCommitted {
                                message: ChatMessage::Assistant {
                                    content: "Back-translation passed".into(),
                                    tool_calls: None,
                                    metadata: None,
                                },
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone(), child_frame.clone()],
                        event: SubAgentEvent::Usage {
                            data: SubAgentUsageRecorded {
                                usage: CallUsage {
                                    attribution: None,
                                    started_at: Some(2_100),
                                    timing: Some(CallTiming {
                                        elapsed_us: 800_000,
                                        first_token_us: Some(100_000),
                                    }),
                                    call_id: "verify-m1".into(),
                                    node: None,
                                    model: "judge-model".into(),
                                    usage: Some(BTreeMap::from([
                                        ("input_tokens".into(), 500),
                                        ("output_tokens".into(), 100),
                                        ("total_tokens".into(), 600),
                                    ])),
                                    error: None,
                                },
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone(), child_frame.clone()],
                        event: SubAgentEvent::RunFinished {
                            data: SubAgentRunFinished {
                                status: "succeeded".into(),
                                error: None,
                                finished_at: Some(2_900),
                                duration_ms: Some(900),
                            },
                        },
                    },
                    // Depth 1 finishes
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::Message {
                            data: SubAgentMessageCommitted {
                                message: ChatMessage::ToolResult {
                                    tool_call_id: "call-verify".into(),
                                    content: "{\"passed\":true}".into(),
                                    metadata: None,
                                },
                            },
                        },
                    },
                    SubAgentEventEnvelope {
                        call_path: vec![parent_frame.clone()],
                        event: SubAgentEvent::RunFinished {
                            data: SubAgentRunFinished {
                                status: "succeeded".into(),
                                error: None,
                                finished_at: Some(4_200),
                                duration_ms: Some(3_200),
                            },
                        },
                    },
                ] {
                    consume(PreviewDelta::from(env))?;
                }
            }
            let messages: Vec<ChatMessage> = serde_json::from_value(json!([
                {
                    "role": "assistant",
                    "content": "Delegating to spec_draft_agent.",
                    "tool_calls": [{
                        "id": "call-draft",
                        "name": "spec_draft_agent",
                        "arguments": {"instruction": "Add rule"}
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call-draft",
                    "content": "{\"status\":\"passed\"}"
                },
                {
                    "role": "assistant",
                    "content": "All set."
                }
            ]))
            .unwrap();
            let mut result = ConversationResult::append(messages);
            result.usages = vec![CallUsage {
                attribution: Some(UsageAttribution {
                    purpose: Some("conversation".into()),
                    profile: None,
                }),
                started_at: Some(900),
                timing: Some(CallTiming {
                    elapsed_us: 4_500_000,
                    first_token_us: Some(200_000),
                }),
                call_id: "root-m1".into(),
                node: None,
                model: "chat-model".into(),
                usage: Some(BTreeMap::from([
                    ("input_tokens".into(), 4000),
                    ("output_tokens".into(), 200),
                    ("total_tokens".into(), 4200),
                ])),
                error: None,
            }];
            Ok(result)
        } else {
            Ok(ConversationResult::assistant("follow-up ok"))
        }
    }
}

#[test]
fn nested_subagents_persist_lazily_isolate_parent_context_and_attribute_usage() {
    let root = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(MultiAgentBackend {
        seen_contexts: Arc::clone(&seen),
    });
    let profile = WorkflowProfile::with_backend("spec", backend).unwrap();
    let host = ChatHost::open(root.path().join("chat.sqlite"), HostConfig::new(profile)).unwrap();
    let session = host.database().create_session("spec", None, None).unwrap();

    let (job, rx) = host.submit_stream(&session.id, "Draft new rule").unwrap();
    let streamed: Vec<_> = std::iter::from_fn(|| rx.recv().ok()).collect();
    let turn_id = job.invocation().turn_id.clone();
    job.join().unwrap();
    assert_eq!(streamed.len(), 10);

    // 1. Persisted hierarchy & lazy display page
    let page = host.database().display_range(&session.id, 0..10).unwrap();
    let slices: Vec<_> = page.turns().collect();
    assert_eq!(slices.len(), 1);
    assert_eq!(slices[0].subagents.len(), 2);

    let draft_run = &slices[0].subagents[0];
    let verify_run = &slices[0].subagents[1];
    assert_eq!(draft_run.agent_name, "spec_draft_agent");
    assert_eq!(draft_run.depth, 1);
    assert_eq!(draft_run.parent_run_id, None);
    assert_eq!(draft_run.parent_tool_call_id, "call-draft");
    assert_eq!(draft_run.state, "succeeded");
    assert_eq!(draft_run.duration_ms, Some(3_200));
    assert_eq!(draft_run.assistant_rounds, 1);
    assert_eq!(draft_run.tool_call_count, 1);
    assert_eq!(draft_run.child_run_count, 1);
    assert_eq!(draft_run.total_tokens, 1500);

    assert_eq!(verify_run.agent_name, "verify_spec_branch");
    assert_eq!(verify_run.depth, 2);
    assert_eq!(
        verify_run.parent_run_id.as_deref(),
        Some(draft_run.id.as_str())
    );
    assert_eq!(verify_run.parent_tool_call_id, "call-verify");
    assert_eq!(verify_run.total_tokens, 600);

    let draft_page = host
        .database()
        .agent_run_page(&draft_run.id, 0..100)
        .unwrap();
    assert_eq!(draft_page.messages.len(), 2);
    assert_eq!(draft_page.children.len(), 1);
    assert_eq!(draft_page.children[0].id, verify_run.id);
    assert!(draft_page.unfinished.is_empty());
    let mf_chat::display::Message::Assistant { content, tools } = &draft_page.messages[0].message
    else {
        panic!("expected assistant message");
    };
    assert_eq!(content.load().unwrap(), "Checking branch verification");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "verify_spec_branch");
    assert!(tools[0].arguments.load().unwrap().contains("spec/demo"));

    // 2. Usage facts include subagent calls under purpose = "subagent"
    let subagent_stats = host
        .database()
        .usage(UsageQuery {
            session_id: Some(session.id.clone()),
            purpose: Some(CallPurpose::SubAgent),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(subagent_stats.overall.attempted_calls, 2);
    assert_eq!(
        subagent_stats.overall.total_tokens.known_subtotal,
        Some(2100)
    );

    let all_stats = host
        .database()
        .usage(UsageQuery {
            session_id: Some(session.id.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all_stats.overall.attempted_calls, 3);
    assert_eq!(all_stats.overall.total_tokens.known_subtotal, Some(6300));

    // 3. Next-turn parent LLM context is strictly isolated (no sub-agent messages leaked)
    host.submit(&session.id, "Next question")
        .unwrap()
        .join()
        .unwrap();
    let contexts = seen.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    let serialized_second = serde_json::to_string(&contexts[1]).unwrap();
    assert!(serialized_second.contains("Delegating to spec_draft_agent."));
    assert!(!serialized_second.contains("Checking branch verification"));
    assert!(!serialized_second.contains("Back-translation passed"));
    drop(contexts);

    // 4. context_tokens ignores subagent usages
    let mixed = vec![
        CallUsage {
            attribution: Some(UsageAttribution {
                purpose: Some("conversation".into()),
                profile: None,
            }),
            started_at: None,
            timing: None,
            call_id: "root".into(),
            node: None,
            model: "chat".into(),
            usage: Some(BTreeMap::from([("total_tokens".into(), 4200)])),
            error: None,
        },
        CallUsage {
            attribution: Some(UsageAttribution {
                purpose: Some("subagent".into()),
                profile: None,
            }),
            started_at: None,
            timing: None,
            call_id: "child".into(),
            node: None,
            model: "lean".into(),
            usage: Some(BTreeMap::from([("total_tokens".into(), 900)])),
            error: None,
        },
    ];
    assert_eq!(context_tokens(&mixed), Some(4200));

    // 5. Turn lookup directly works too, while child sub-agent sessions stay hidden from top-level list_sessions.
    assert_eq!(host.database().agent_run_tree(&turn_id).unwrap().len(), 2);
    let listed = host.database().list_sessions(false, 50, None).unwrap();
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].id, session.id);
    assert!(
        host.database()
            .agent_run_summary(&session.id)
            .unwrap()
            .is_none()
    );
    let child_session = host.database().session(&draft_run.id).unwrap();
    assert_eq!(child_session.title, "spec_draft_agent");
}

#[test]
fn interrupted_subagent_runs_recover_and_preserve_unfinished_drafts() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("chat.sqlite");
    let db = ChatDatabase::open(&path).unwrap();
    let session = db.create_session("spec", None, None).unwrap();
    let started = db
        .begin_turn(
            &session.id,
            "Run draft",
            ModelIdentity {
                model: Some("chat".into()),
                profile: "spec".into(),
            },
            None,
        )
        .unwrap();
    let frame = AgentCallFrame {
        model_call_id: "m1".into(),
        tool_call_id: "t1".into(),
        name: "spec_draft_agent".into(),
    };
    db.record_subagent_event(
        &started.invocation,
        &SubAgentEventEnvelope {
            call_path: vec![frame.clone()],
            event: SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: "spec_draft_agent".into(),
                    model: Some("lean".into()),
                    started_at: Some(1_000),
                },
            },
        },
    )
    .unwrap();
    db.record_subagent_event(
        &started.invocation,
        &SubAgentEventEnvelope {
            call_path: vec![frame.clone()],
            event: SubAgentEvent::Text {
                delta: TextDelta {
                    model_call_id: "sub-m1".into(),
                    text: "partial lean proof".into(),
                },
            },
        },
    )
    .unwrap();
    db.record_subagent_event(
        &started.invocation,
        &SubAgentEventEnvelope {
            call_path: vec![frame.clone()],
            event: SubAgentEvent::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "sub-m1".into(),
                    index: 0,
                    arguments: "{\"path\":\"spec.md\"}".into(),
                    id: Some("sub-t1".into()),
                    name: Some("edit_spec_file".into()),
                },
            },
        },
    )
    .unwrap();
    db.record_subagent_event(
        &started.invocation,
        &SubAgentEventEnvelope {
            call_path: vec![frame],
            event: SubAgentEvent::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ToolOutputContext {
                        model_call_id: "sub-m1".into(),
                        tool_call_id: "sub-t1".into(),
                        name: "edit_spec_file".into(),
                    },
                    value: "checking...".into(),
                },
            },
        },
    )
    .unwrap();
    drop(db);

    // Reopen simulates crash recovery
    let reopened = ChatDatabase::open(&path).unwrap();
    let runs = reopened
        .agent_run_tree(&started.invocation.turn_id)
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, "interrupted");
    assert_eq!(runs[0].error.as_deref(), Some("previous owner exited"));

    let page = reopened.agent_run_page(&runs[0].id, 0..10).unwrap();
    assert_eq!(page.unfinished.len(), 3);
    assert_eq!(
        page.unfinished[0].text.load().unwrap(),
        "partial lean proof"
    );
    assert_eq!(page.unfinished[2].text.load().unwrap(), "checking...");
}

#[test]
fn compaction_and_tool_metrics_isolate_nested_subagents() {
    // Compaction inside a bound sub-agent scope is claimed by SubAgentObserver so
    // workflow.rs skips feeding it to the root CallEventCollector (CompactionActivity).
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let emitted_sink = Arc::clone(&emitted);
    let observer = mf_chat::SubAgentObserver::new(move |env| {
        emitted_sink.lock().unwrap().push(env);
    });
    let tool_scope = vec![
        LoopPathEntry::Call {
            call_id: "agent".into(),
        },
        LoopPathEntry::Loop {
            loop_id: LoopPathEntry::binding_key("dispatch", "body"),
            index: 0.try_into().unwrap(),
        },
    ];
    observer.observe_snapshot(
        &tool_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "root-m1",
                "call": {"id": "tc-draft", "name": "draft", "arguments": {}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );

    let mut collector = CallEventCollector::default();
    let nested_usage = CallUsage {
        attribution: Some(UsageAttribution {
            purpose: Some("compaction".into()),
            profile: None,
        }),
        started_at: None,
        timing: None,
        call_id: "nested-compact".into(),
        node: Some(UsageNode {
            id: "summarize".into(),
            kind: "builtin.llm".into(),
            path: vec![
                UsageScope {
                    node: "agent".into(),
                    index: 0,
                },
                UsageScope {
                    node: LoopPathEntry::binding_key("dispatch", "body"),
                    index: 0,
                },
                UsageScope {
                    node: LoopPathEntry::binding_key("execute", "draft"),
                    index: 0,
                },
                UsageScope {
                    node: "compact".into(),
                    index: 0,
                },
            ],
        }),
        model: "m".into(),
        usage: None,
        error: None,
    };
    let nested_started = EventRecord {
        name: mfn_llm::REQUEST_STARTED_EVENT.into(),
        time_unix_nano: 1_000_000_000,
        body: serde_json::to_value(&nested_usage).unwrap(),
        trace_context: None,
    };
    assert!(observer.observe_call_event(&nested_started));
    let nested_finished = EventRecord {
        name: mfn_llm::REQUEST_FINISHED_EVENT.into(),
        time_unix_nano: 1_250_000_000,
        body: serde_json::to_value(&nested_usage).unwrap(),
        trace_context: None,
    };
    assert!(observer.observe_call_event(&nested_finished));
    assert!(!collector.has_active_purpose("compaction"));

    // Root compaction outside any bound tool scope is NOT claimed by SubAgentObserver.
    let root_usage = CallUsage {
        attribution: Some(UsageAttribution {
            purpose: Some("compaction".into()),
            profile: None,
        }),
        started_at: None,
        timing: None,
        call_id: "root-compact".into(),
        node: Some(UsageNode {
            id: "summarize".into(),
            kind: "builtin.llm".into(),
            path: vec![
                UsageScope {
                    node: "agent".into(),
                    index: 0,
                },
                UsageScope {
                    node: "compact".into(),
                    index: 0,
                },
            ],
        }),
        model: "m".into(),
        usage: None,
        error: None,
    };
    let root_started = EventRecord {
        name: mfn_llm::REQUEST_STARTED_EVENT.into(),
        time_unix_nano: 2_000_000_000,
        body: serde_json::to_value(&root_usage).unwrap(),
        trace_context: None,
    };
    assert!(!observer.observe_call_event(&root_started));
    collector.observe(&root_started).unwrap();
    assert!(collector.has_active_purpose("compaction"));

    // Nested sub-agent tool snapshots, calls, and iteration nodes must not leak into
    // top-level ToolExecutionMetrics.
    let metrics = ToolExecutionMetrics::default();
    let run = RunId::new();
    let route_key = LoopPathEntry::binding_key("execute", "spec_draft_agent");
    let parent_scope = vec![LoopPathEntry::Call {
        call_id: "dispatch".into(),
    }];
    let child_scope = vec![
        LoopPathEntry::Call {
            call_id: "dispatch".into(),
        },
        LoopPathEntry::Call {
            call_id: route_key.clone(),
        },
        LoopPathEntry::Call {
            call_id: "dispatch".into(),
        },
    ];
    let call_inputs = |id: &str, name: &str| {
        ValueRef::from(json!({"call": {"id": id, "name": name, "arguments": {}}}))
    };
    metrics.observe_snapshot(
        run,
        &parent_scope,
        &call_inputs("outer-1", "spec_draft_agent"),
    );
    metrics.observe_snapshot(run, &child_scope, &call_inputs("inner-1", "staging_verify"));
    let workflow_id = WorkflowId::from_definition(&"fixture", &[]).unwrap();
    metrics.observe(
        LocalRecord::Finite(&LifecycleEvent {
            run_id: run,
            workflow_id: workflow_id.clone(),
            sequence: 1.try_into().unwrap(),
            event: Event::CallStarted {
                path: vec![
                    LoopPathEntry::Call {
                        call_id: "dispatch".into(),
                    },
                    LoopPathEntry::Call {
                        call_id: route_key.clone(),
                    },
                ],
                elapsed_ns: 1.try_into().unwrap(),
            },
        }),
        false,
    );
    // Deeper call inside the sub-agent is ignored by ToolExecutionMetrics.
    metrics.observe(
        LocalRecord::Finite(&LifecycleEvent {
            run_id: run,
            workflow_id,
            sequence: 2.try_into().unwrap(),
            event: Event::CallStarted {
                path: vec![
                    LoopPathEntry::Call {
                        call_id: "dispatch".into(),
                    },
                    LoopPathEntry::Call { call_id: route_key },
                    LoopPathEntry::Call {
                        call_id: "agent".into(),
                    },
                ],
                elapsed_ns: 2.try_into().unwrap(),
            },
        }),
        false,
    );
    let snap = metrics.snapshot();
    assert!(snap.contains_key("outer-1"));
    assert!(!snap.contains_key("inner-1"));
}

fn stream_tool_call(content: &str, id: &str, name: &str, arguments: &str) -> Reply {
    let mut reply = Reply::stream_text("");
    let chunks = [
        json!({"content": content}),
        json!({"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]}),
    ];
    reply.body = chunks
        .into_iter()
        .map(|delta| {
            let chunk = json!({
                "id": "resp-stream",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": "fixture",
                "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
            });
            format!("data: {chunk}\n\n")
        })
        .collect();
    let finish = json!({
        "id": "resp-stream",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fixture",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    reply
        .body
        .push_str(&format!("data: {finish}\n\ndata: [DONE]\n\n"));
    reply
}

fn json_tool_call(
    content: &str,
    id: &str,
    name: &str,
    arguments: &str,
    input_tokens: i64,
    output_tokens: i64,
) -> Reply {
    Reply::json(json!({
        "id": format!("resp-{id}"),
        "object": "chat.completion",
        "created": 0,
        "model": "fixture",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": output_tokens,
            "total_tokens": input_tokens + output_tokens
        }
    }))
}

fn json_text(content: &str, input_tokens: i64, output_tokens: i64) -> Reply {
    Reply::json(json!({
        "id": "resp-text",
        "object": "chat.completion",
        "created": 0,
        "model": "fixture",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": output_tokens,
            "total_tokens": input_tokens + output_tokens
        }
    }))
}

#[test]
fn example_chat_subagent_flow_projects_nested_runs_from_telemetry() {
    let server = Server::start(vec![
        // 1. Root agent delegates to depth-1 `researcher` sub-agent.
        stream_tool_call(
            "Delegating to researcher.",
            "call-researcher",
            "researcher",
            r#"{"task":"Compute 6 * 7 and review"}"#,
        ),
        // 2. Depth-1 `researcher` round 1 calls leaf tool `calculator` (not a sub-agent).
        json_tool_call(
            "Computing 6 * 7 first.",
            "call-calc",
            "calculator",
            r#"{"operation":"multiply","left":6,"right":7}"#,
            100,
            20,
        ),
        // 3. Depth-1 `researcher` round 2 calls depth-2 `reviewer` sub-agent.
        json_tool_call(
            "Asking reviewer to double-check 42.",
            "call-reviewer",
            "reviewer",
            r#"{"draft":"6 * 7 = 42"}"#,
            140,
            25,
        ),
        // 4. Depth-2 `reviewer` round 1 calls depth-3 `fact_checker` sub-agent.
        json_tool_call(
            "Checking arithmetic claim with fact_checker.",
            "call-fact-check",
            "fact_checker",
            r#"{"claim":"6 * 7 = 42"}"#,
            80,
            15,
        ),
        // 5. Depth-3 `fact_checker` round 1 confirms the claim.
        json_text("Confirmed: 6 * 7 = 42.", 50, 10),
        // 6. Depth-2 `reviewer` round 2 returns verdict.
        json_text("Verified: 6 * 7 = 42 is correct.", 90, 20),
        // 7. Depth-1 `researcher` round 3 returns final summary to root.
        json_text("Calculation 42 verified by reviewer.", 180, 30),
        // 8. Root agent gives final answer to user.
        Reply::stream_text("The answer is 42 (verified)."),
    ]);

    let profile = WorkflowProfile::from_path(
        "subagent-example",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-subagent-flow.json"),
        WorkflowArguments::try_from(json!({
            "params.model": "fixture",
            "params.base_url": server.base_url,
            "params.api_key": "synthetic-private-key"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_titles = false;
    config.automatic_compaction.enabled = false;

    let root = tempfile::tempdir().unwrap();
    let host = ChatHost::open(root.path().join("chat.sqlite"), config).unwrap();
    let session = host
        .database()
        .create_session("subagent-example", None, Some("Sub-agent demo".into()))
        .unwrap();

    let (job, rx) = host
        .submit_stream(&session.id, "What is 6 * 7? Please verify.")
        .unwrap();
    let streamed: Vec<_> = std::iter::from_fn(|| rx.recv().ok()).collect();
    let turn_id = job.invocation().turn_id.clone();
    let completion = job.join().unwrap();
    assert_eq!(
        completion.result.final_text(),
        Some("The answer is 42 (verified).")
    );

    // Live stream must have received observer-projected SubAgent events for both nested runs.
    let subagent_events: Vec<_> = streamed
        .iter()
        .filter_map(|ev| match &ev.delta {
            PreviewDelta::SubAgent { delta } => Some(delta),
            _ => None,
        })
        .collect();
    assert!(
        subagent_events
            .iter()
            .any(|e| matches!(&e.event, SubAgentEvent::RunStarted { data } if data.agent_name == "researcher"))
    );
    assert!(subagent_events.iter().any(
        |e| matches!(&e.event, SubAgentEvent::RunStarted { data } if data.agent_name == "reviewer")
    ));
    assert!(subagent_events.iter().any(|e| {
        matches!(&e.event, SubAgentEvent::RunStarted { data } if data.agent_name == "fact_checker")
    }));

    // SQLite must contain exactly 3 runs (researcher depth 1 -> reviewer depth 2 -> fact_checker depth 3);
    // plain leaf tool `calculator` must NOT become an agent_runs row.
    let runs = host.database().agent_run_tree(&turn_id).unwrap();
    assert_eq!(runs.len(), 3, "unexpected runs: {runs:#?}");
    let researcher = &runs[0];
    let reviewer = &runs[1];
    let fact_checker = &runs[2];

    assert_eq!(researcher.agent_name, "researcher");
    assert_eq!(researcher.depth, 1);
    assert_eq!(researcher.parent_run_id, None);
    assert_eq!(researcher.parent_tool_call_id, "call-researcher");
    assert_eq!(researcher.state, "succeeded");
    assert_eq!(researcher.model.as_deref(), Some("fixture"));
    assert_eq!(researcher.assistant_rounds, 3);
    assert_eq!(researcher.tool_call_count, 2);
    assert_eq!(researcher.child_run_count, 1);
    assert_eq!(researcher.total_tokens, 120 + 165 + 210);
    assert!(researcher.duration_ms.is_some());

    assert_eq!(reviewer.agent_name, "reviewer");
    assert_eq!(reviewer.depth, 2);
    assert_eq!(
        reviewer.parent_run_id.as_deref(),
        Some(researcher.id.as_str())
    );
    assert_eq!(reviewer.parent_tool_call_id, "call-reviewer");
    assert_eq!(reviewer.state, "succeeded");
    assert_eq!(reviewer.model.as_deref(), Some("fixture"));
    assert_eq!(reviewer.assistant_rounds, 2);
    assert_eq!(reviewer.tool_call_count, 1);
    assert_eq!(reviewer.child_run_count, 1);
    assert_eq!(reviewer.total_tokens, 95 + 110);

    assert_eq!(fact_checker.agent_name, "fact_checker");
    assert_eq!(fact_checker.depth, 3);
    assert_eq!(
        fact_checker.parent_run_id.as_deref(),
        Some(reviewer.id.as_str())
    );
    assert_eq!(fact_checker.parent_tool_call_id, "call-fact-check");
    assert_eq!(fact_checker.state, "succeeded");
    assert_eq!(fact_checker.model.as_deref(), Some("fixture"));
    assert_eq!(fact_checker.assistant_rounds, 1);
    assert_eq!(fact_checker.tool_call_count, 0);
    assert_eq!(fact_checker.child_run_count, 0);
    assert_eq!(fact_checker.total_tokens, 60);

    // Inspect persisted transcripts across all 3 nested levels.
    let researcher_page = host
        .database()
        .agent_run_page(&researcher.id, 0..50)
        .unwrap();
    assert_eq!(researcher_page.children.len(), 1);
    assert_eq!(researcher_page.children[0].id, reviewer.id);
    // 3 assistant messages + 2 tool results (calculator + reviewer).
    assert_eq!(
        researcher_page.messages.len(),
        5,
        "researcher messages: {:#?}",
        researcher_page.messages
    );
    let researcher_texts: Vec<String> = researcher_page
        .messages
        .iter()
        .map(|rec| match &rec.message {
            mf_chat::display::Message::Assistant { content, .. } => content.load().unwrap(),
            mf_chat::display::Message::ToolResult { content, .. } => content.load().unwrap(),
            _ => String::new(),
        })
        .collect();
    assert!(
        researcher_texts
            .iter()
            .any(|t| t.contains("Computing 6 * 7 first."))
    );
    assert!(researcher_texts.iter().any(|t| t.contains("42")));
    assert!(
        researcher_texts
            .iter()
            .any(|t| t.contains("Calculation 42 verified by reviewer."))
    );

    let reviewer_page = host.database().agent_run_page(&reviewer.id, 0..50).unwrap();
    assert_eq!(reviewer_page.children.len(), 1);
    assert_eq!(reviewer_page.children[0].id, fact_checker.id);
    // 2 assistant messages + 1 tool result (fact_checker).
    assert_eq!(reviewer_page.messages.len(), 3);
    let reviewer_texts: Vec<String> = reviewer_page
        .messages
        .iter()
        .map(|rec| match &rec.message {
            mf_chat::display::Message::Assistant { content, .. } => content.load().unwrap(),
            mf_chat::display::Message::ToolResult { content, .. } => content.load().unwrap(),
            _ => String::new(),
        })
        .collect();
    assert!(
        reviewer_texts
            .iter()
            .any(|t| t.contains("Checking arithmetic claim with fact_checker."))
    );
    assert!(
        reviewer_texts
            .iter()
            .any(|t| t.contains("Verified: 6 * 7 = 42 is correct."))
    );

    let fact_checker_page = host
        .database()
        .agent_run_page(&fact_checker.id, 0..50)
        .unwrap();
    assert_eq!(fact_checker_page.messages.len(), 1);
    let mf_chat::display::Message::Assistant { content, .. } =
        &fact_checker_page.messages[0].message
    else {
        panic!("expected fact_checker assistant message");
    };
    assert_eq!(content.load().unwrap(), "Confirmed: 6 * 7 = 42.");

    // Parent transcript remains strictly isolated from sub-agent internal rounds.
    let root_messages = host.database().messages(&session.id, 50, None).unwrap();
    let root_json = serde_json::to_string(
        &root_messages
            .messages
            .iter()
            .map(|r| &r.message)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(root_json.contains("Delegating to researcher."));
    assert!(root_json.contains("The answer is 42 (verified)."));
    assert!(!root_json.contains("Computing 6 * 7 first."));
    assert!(!root_json.contains("Asking reviewer to double-check 42."));
    assert!(!root_json.contains("Confirmed: 6 * 7 = 42."));

    // Usage query attributes all 6 sub-agent LLM calls across all 3 levels under purpose = "subagent".
    let sub_usage = host
        .database()
        .usage(UsageQuery {
            session_id: Some(session.id.clone()),
            purpose: Some(CallPurpose::SubAgent),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sub_usage.overall.attempted_calls, 6);
    assert_eq!(
        sub_usage.overall.total_tokens.known_subtotal,
        Some(120 + 165 + 210 + 95 + 110 + 60)
    );
}

#[test]
fn parallel_nested_subagents_and_final_tool_call_termination() {
    // 1. Two `researcher` sub-agents invoked concurrently in one root tool round via
    //    `mf-chat.tool-uses` (`builtin.iteration`, mode = parallel).
    let mut root_parallel_call = Reply::stream_text("");
    let chunk = json!({
        "id": "resp-parallel",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fixture",
        "choices": [{
            "index": 0,
            "delta": {
                "content": "Running two researchers in parallel.",
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call-res-a",
                        "type": "function",
                        "function": {"name": "researcher", "arguments": r#"{"task":"Task A"}"#}
                    },
                    {
                        "index": 1,
                        "id": "call-res-b",
                        "type": "function",
                        "function": {"name": "researcher", "arguments": r#"{"task":"Task B"}"#}
                    }
                ]
            },
            "finish_reason": null
        }]
    });
    let finish = json!({
        "id": "resp-parallel",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fixture",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    root_parallel_call.body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");

    let server = Server::start(vec![
        root_parallel_call,
        // Both parallel researchers reply directly (request arrival order between A and B is concurrent).
        json_text("Researcher parallel result 1.", 70, 15),
        json_text("Researcher parallel result 2.", 80, 20),
        Reply::stream_text("Combined both parallel research results."),
    ]);

    let profile = WorkflowProfile::from_path(
        "subagent-parallel",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-subagent-flow.json"),
        WorkflowArguments::try_from(json!({
            "params.model": "fixture",
            "params.base_url": server.base_url,
            "params.api_key": "synthetic-private-key"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_titles = false;
    config.automatic_compaction.enabled = false;

    let root = tempfile::tempdir().unwrap();
    let host = ChatHost::open(root.path().join("chat.sqlite"), config).unwrap();
    let session = host
        .database()
        .create_session("subagent-parallel", None, None)
        .unwrap();

    let (job, _rx) = host.submit_stream(&session.id, "Compare A and B").unwrap();
    let turn_id = job.invocation().turn_id.clone();
    let completion = job.join().unwrap();
    assert_eq!(
        completion.result.final_text(),
        Some("Combined both parallel research results.")
    );

    let runs = host.database().agent_run_tree(&turn_id).unwrap();
    assert_eq!(
        runs.len(),
        2,
        "expected 2 parallel sub-agent runs: {runs:#?}"
    );
    let tool_ids: std::collections::BTreeSet<&str> = runs
        .iter()
        .map(|r| r.parent_tool_call_id.as_str())
        .collect();
    assert_eq!(
        tool_ids,
        std::collections::BTreeSet::from(["call-res-a", "call-res-b"])
    );
    assert!(runs.iter().all(|r| r.depth == 1 && r.state == "succeeded"));
    assert_eq!(
        runs.iter().map(|r| r.total_tokens).sum::<i64>(),
        (70 + 15) + (80 + 20)
    );

    // 2. Final tool call termination (binding via router `stream_context` fallback,
    //    LLM commits a tool call and router completes immediately without a ToolResult).
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&envelopes);
    let observer = mf_chat::SubAgentObserver::new(move |env| {
        sink.lock().unwrap().push(env);
    });
    let router_scope = vec![LoopPathEntry::Loop {
        loop_id: LoopPathEntry::binding_key("dispatch", "body"),
        index: 0.try_into().unwrap(),
    }];
    let llm_scope = vec![
        LoopPathEntry::Loop {
            loop_id: LoopPathEntry::binding_key("dispatch", "body"),
            index: 0.try_into().unwrap(),
        },
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "submitter"),
        },
    ];
    observer.observe_snapshot(
        &router_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "route": "submitter",
                "arguments": {"task": "decide"},
                "stream_context": {
                    "model_call_id": "root-m2",
                    "tool_call_id": "call-submitter",
                    "name": "submitter"
                }
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "outcome": "tool_calls",
                "status": "succeeded",
                "messages": [{
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "tc-final",
                        "name": "submit_verdict",
                        "arguments": {"approved": true}
                    }]
                }],
                "usages": [{
                    "call_id": "sub-final-m1",
                    "model": "fixture",
                    "usage": {"input_tokens": 30, "output_tokens": 10, "total_tokens": 40}
                }]
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );
    observer.observe_snapshot(
        &router_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "route": "submitter",
                "arguments": {"task": "decide"}
            })),
            outputs: ValueRef::from(json!({
                "result": {"outputs": {"status": "succeeded", "approved": true}}
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );

    let recorded = envelopes.lock().unwrap();
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::RunStarted { data } if data.agent_name == "submitter"
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::Message { data }
            if matches!(&data.message, ChatMessage::Assistant { tool_calls: Some(tcs), .. } if tcs.len() == 1 && tcs[0].name == "submit_verdict")
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::RunFinished { data } if data.status == "succeeded" && data.error.is_none()
    )));
}

#[test]
fn subagent_observer_handles_streaming_progress_failures_redaction_and_open_runs() {
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&envelopes);
    let observer = Arc::new(mf_chat::SubAgentObserver::new(move |env| {
        sink.lock().unwrap().push(env);
    }));

    // Verify OpenTelemetry context propagation of SubAgentObserver::enter / current.
    assert!(mf_chat::SubAgentObserver::current().is_none());
    {
        let _guard = mf_chat::SubAgentObserver::enter(Arc::clone(&observer));
        assert!(mf_chat::SubAgentObserver::current().is_some());
    }
    assert!(mf_chat::SubAgentObserver::current().is_none());

    let parent_scope = vec![LoopPathEntry::Loop {
        loop_id: LoopPathEntry::binding_key("dispatch", "body"),
        index: 0.try_into().unwrap(),
    }];
    let parent_llm_scope = vec![
        parent_scope[0].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "worker"),
        },
    ];
    let leaf_scope = vec![
        parent_scope[0].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "worker"),
        },
        LoopPathEntry::Loop {
            loop_id: LoopPathEntry::binding_key("dispatch", "body"),
            index: 0.try_into().unwrap(),
        },
    ];
    let leaf_inner_scope = vec![
        leaf_scope[0].clone(),
        leaf_scope[1].clone(),
        leaf_scope[2].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "bash"),
        },
    ];

    // Bind parent without explicit model_call_id first, then refine with explicit model_call_id.
    observer.observe_snapshot(
        &parent_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "call": {"id": "tc-worker", "name": "worker", "arguments": {"task": "work"}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &parent_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "root-m9",
                "call": {"id": "tc-worker", "name": "worker", "arguments": {"task": "work"}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );

    // Emit streaming text delta + tool_call_delta + FIRST_OUTPUT_EVENT.
    let started_usage = CallUsage {
        attribution: None,
        started_at: Some(5_000),
        timing: None,
        call_id: "worker-m1".into(),
        node: Some(UsageNode {
            id: "model".into(),
            kind: "builtin.llm".into(),
            path: vec![
                UsageScope {
                    node: LoopPathEntry::binding_key("dispatch", "body"),
                    index: 0,
                },
                UsageScope {
                    node: LoopPathEntry::binding_key("execute", "worker"),
                    index: 0,
                },
            ],
        }),
        model: "worker-model".into(),
        usage: None,
        error: None,
    };
    assert!(observer.observe_call_event(&EventRecord {
        name: mfn_llm::REQUEST_STARTED_EVENT.into(),
        time_unix_nano: 5_000_000_000,
        body: serde_json::to_value(&started_usage).unwrap(),
        trace_context: None,
    }));
    assert!(observer.observe_call_event(&EventRecord {
        name: mfn_llm::FIRST_OUTPUT_EVENT.into(),
        time_unix_nano: 5_100_000_000,
        body: json!({"call_id": "worker-m1"}),
        trace_context: None,
    }));
    observer.observe_snapshot(
        &parent_llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "delta": {"model_call_id": "worker-m1", "text": "thinking..."}
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Emitted,
            error: None,
        },
    );
    observer.observe_snapshot(
        &parent_llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "tool_call_delta": {
                    "model_call_id": "worker-m1",
                    "index": 0,
                    "id": "tc-bash",
                    "name": "bash",
                    "arguments": "{\"cmd\":\"ls\"}"
                }
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Emitted,
            error: None,
        },
    );
    assert!(observer.observe_call_event(&EventRecord {
        name: mfn_llm::REQUEST_FINISHED_EVENT.into(),
        time_unix_nano: 5_600_000_000,
        body: serde_json::to_value(&started_usage).unwrap(),
        trace_context: None,
    }));

    // Bind leaf tool `bash` inside worker, emit oversized progress string, then redacted tool result.
    observer.observe_snapshot(
        &leaf_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "call": {"id": "tc-bash", "name": "bash", "arguments": {"cmd": "ls"}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    let huge_progress = "é".repeat(10_000); // > 16 KiB UTF-8 multi-byte truncation check
    observer.observe_snapshot(
        &leaf_inner_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({"progress": huge_progress})),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Emitted,
            error: None,
        },
    );
    observer.observe_snapshot(
        &leaf_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "call": {"id": "tc-bash", "name": "bash", "arguments": {"cmd": "ls"}}
            })),
            outputs: ValueRef::from(json!({"result": "[REDACTED]"})),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );

    // Record inner node failure error and router outputs.status == "failed".
    observer.observe_snapshot(
        &parent_llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Failed,
            error: Some("inner llm failed".into()),
        },
    );
    observer.observe_snapshot(
        &parent_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({"route": "worker", "arguments": {}})),
            outputs: ValueRef::from(json!({
                "result": {"outputs": {"status": "failed", "error": "rate limited"}}
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );

    // Separate run that fails via router result.error, plus a nested open run closed by finish_open_runs.
    let err_scope = vec![LoopPathEntry::Loop {
        loop_id: LoopPathEntry::binding_key("dispatch", "body"),
        index: 1.try_into().unwrap(),
    }];
    let err_llm_scope = vec![
        err_scope[0].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "broken"),
        },
    ];
    observer.observe_snapshot(
        &err_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "root-m9",
                "call": {"id": "tc-broken", "name": "broken", "arguments": {}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &err_llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "delta": {"model_call_id": "broken-m1", "text": "partial"}
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Emitted,
            error: None,
        },
    );
    observer.observe_snapshot(
        &err_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({"route": "broken", "arguments": {}})),
            outputs: ValueRef::from(json!({"result": {"error": "route exploded"}})),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );

    // Open run + nested child closed by finish_open_runs (deepest first).
    let open_parent = vec![LoopPathEntry::Loop {
        loop_id: LoopPathEntry::binding_key("dispatch", "body"),
        index: 2.try_into().unwrap(),
    }];
    let open_child = vec![
        open_parent[0].clone(),
        LoopPathEntry::Loop {
            loop_id: LoopPathEntry::binding_key("dispatch", "body"),
            index: 0.try_into().unwrap(),
        },
    ];
    let open_child_llm = vec![
        open_child[0].clone(),
        open_child[1].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "inner"),
        },
    ];
    observer.observe_snapshot(
        &open_parent,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "root-m9",
                "call": {"id": "tc-open-parent", "name": "outer", "arguments": {}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &open_child,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "outer-m1",
                "call": {"id": "tc-open-child", "name": "inner", "arguments": {}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &open_child_llm,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "delta": {"model_call_id": "inner-m1", "text": "still running"}
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Emitted,
            error: None,
        },
    );
    observer.finish_open_runs("cancelled", Some("user interrupted"));

    let recorded = envelopes.lock().unwrap();
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::Text { delta } if delta.text == "thinking..."
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::ToolCall { delta } if delta.name.as_deref() == Some("bash")
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::ToolOutput { delta }
            if delta.context.name == "bash" && delta.value.len() <= 16 * 1024
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::Message { data }
            if matches!(&data.message, ChatMessage::ToolResult { tool_call_id, content, .. } if tool_call_id == "tc-bash" && content == "[REDACTED]")
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::RunFinished { data }
            if data.status == "failed" && data.error.as_deref() == Some("rate limited") && data.duration_ms == Some(600)
    )));
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::RunFinished { data }
            if data.status == "failed" && data.error.as_deref() == Some("route exploded")
    )));
    // Deepest child (`inner`) finishes before `outer` when finish_open_runs is called.
    let cancelled_names: Vec<&str> = recorded
        .iter()
        .filter_map(|e| match &e.event {
            SubAgentEvent::RunFinished { data } if data.status == "cancelled" => {
                Some(e.call_path.last().unwrap().name.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(cancelled_names, vec!["inner", "outer"]);
}

#[test]
fn subagent_validation_summary_queries_and_direct_node_failures() {
    let valid_frame = AgentCallFrame {
        model_call_id: "m1".into(),
        tool_call_id: "t1".into(),
        name: "worker".into(),
    };
    // AgentCallFrame & SubAgentEventEnvelope validation errors.
    for bad_frame in [
        AgentCallFrame {
            model_call_id: " ".into(),
            tool_call_id: "t1".into(),
            name: "w".into(),
        },
        AgentCallFrame {
            model_call_id: "m1".into(),
            tool_call_id: "".into(),
            name: "w".into(),
        },
        AgentCallFrame {
            model_call_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: " ".into(),
        },
    ] {
        assert!(bad_frame.validate().is_err());
    }
    let invalid_envelopes = [
        // Empty call_path
        SubAgentEventEnvelope {
            call_path: vec![],
            event: SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: "w".into(),
                    model: None,
                    started_at: None,
                },
            },
        },
        // Excessively deep call_path
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone(); 17],
            event: SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: "w".into(),
                    model: None,
                    started_at: None,
                },
            },
        },
        // Blank agent_name
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: " ".into(),
                    model: None,
                    started_at: None,
                },
            },
        },
        // Empty text delta
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::Text {
                delta: TextDelta {
                    model_call_id: "m1".into(),
                    text: String::new(),
                },
            },
        },
        // Invalid tool call delta (blank model_call_id + empty payload)
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "m1".into(),
                    index: 0,
                    arguments: String::new(),
                    id: None,
                    name: None,
                },
            },
        },
        // Invalid tool call delta (blank id hint with empty arguments)
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "m1".into(),
                    index: 0,
                    arguments: String::new(),
                    id: Some(" ".into()),
                    name: None,
                },
            },
        },
        // Invalid tool output (blank name)
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ToolOutputContext {
                        model_call_id: "m1".into(),
                        tool_call_id: "t1".into(),
                        name: "".into(),
                    },
                    value: "ok".into(),
                },
            },
        },
        // Invalid RunFinished status
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::RunFinished {
                data: SubAgentRunFinished {
                    status: "bogus".into(),
                    error: None,
                    finished_at: None,
                    duration_ms: None,
                },
            },
        },
        // Negative duration_ms
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::RunFinished {
                data: SubAgentRunFinished {
                    status: "succeeded".into(),
                    error: None,
                    finished_at: None,
                    duration_ms: Some(-5),
                },
            },
        },
    ];
    for env in invalid_envelopes {
        assert!(
            env.validate().is_err(),
            "expected invalid envelope: {env:?}"
        );
    }

    // ChatDatabase::agent_run_summary, User message in agent_run_page, derived total_tokens, and missing run_id.
    let root = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(root.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("spec", None, None).unwrap();
    let started = db
        .begin_turn(
            &session.id,
            "check",
            ModelIdentity {
                model: Some("chat".into()),
                profile: "spec".into(),
            },
            None,
        )
        .unwrap();
    for env in [
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: "worker".into(),
                    model: Some("m".into()),
                    started_at: Some(100),
                },
            },
        },
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::Message {
                data: SubAgentMessageCommitted {
                    message: ChatMessage::User {
                        content: "sub-task prompt".into(),
                        metadata: None,
                    },
                },
            },
        },
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::Usage {
                data: SubAgentUsageRecorded {
                    usage: CallUsage {
                        attribution: None,
                        started_at: Some(120),
                        timing: None,
                        call_id: "sub-u1".into(),
                        node: None,
                        model: "m".into(),
                        usage: Some(BTreeMap::from([
                            ("input_tokens".into(), 40),
                            ("output_tokens".into(), 15),
                        ])),
                        error: None,
                    },
                },
            },
        },
        SubAgentEventEnvelope {
            call_path: vec![valid_frame.clone()],
            event: SubAgentEvent::Usage {
                data: SubAgentUsageRecorded {
                    usage: CallUsage {
                        attribution: None,
                        started_at: Some(125),
                        timing: Some(CallTiming {
                            elapsed_us: 1000,
                            first_token_us: Some(200),
                        }),
                        call_id: "sub-u1".into(),
                        node: None,
                        model: "m".into(),
                        usage: Some(BTreeMap::from([
                            ("input_tokens".into(), 40),
                            ("output_tokens".into(), 15),
                        ])),
                        error: None,
                    },
                },
            },
        },
        SubAgentEventEnvelope {
            call_path: vec![valid_frame],
            event: SubAgentEvent::RunFinished {
                data: SubAgentRunFinished {
                    status: "succeeded".into(),
                    error: None,
                    finished_at: Some(250),
                    duration_ms: Some(150),
                },
            },
        },
    ] {
        db.record_subagent_event(&started.invocation, &env).unwrap();
    }
    let runs = db.agent_run_tree(&started.invocation.turn_id).unwrap();
    let summary = db.agent_run_summary(&runs[0].id).unwrap().unwrap();
    assert_eq!(summary.total_tokens, 55);
    assert!(db.agent_run_summary("missing-run-id").unwrap().is_none());
    assert!(db.agent_run_page("missing-run-id", 0..10).is_err());
    let page = db.agent_run_page(&runs[0].id, 0..10).unwrap();
    assert_eq!(page.messages.len(), 1);
    assert!(matches!(
        page.messages[0].message,
        mf_chat::display::Message::User { .. }
    ));

    // SubAgentObserver: SnapshotOutcome::Failed directly on bound scope & failed LLM snapshot.
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&envelopes);
    let observer = mf_chat::SubAgentObserver::new(move |env| {
        sink.lock().unwrap().push(env);
    });
    let scope = vec![LoopPathEntry::Loop {
        loop_id: LoopPathEntry::binding_key("dispatch", "body"),
        index: 0.try_into().unwrap(),
    }];
    let llm_scope = vec![
        scope[0].clone(),
        LoopPathEntry::Call {
            call_id: LoopPathEntry::binding_key("execute", "worker"),
        },
    ];
    observer.observe_snapshot(
        &scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::from(json!({
                "model_call_id": "m1",
                "call": {"id": "tc-1", "name": "worker", "arguments": {}}
            })),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Started,
            error: None,
        },
    );
    observer.observe_snapshot(
        &llm_scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::from(json!({
                "outcome": "failed",
                "status": "failed",
                "error": "upstream timeout",
                "usages": [{
                    "call_id": "sub-err-1",
                    "model": "m",
                    "error": "upstream timeout"
                }]
            })),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Succeeded,
            error: None,
        },
    );
    observer.observe_snapshot(
        &scope,
        &mf_runtime::NodeSnapshot {
            inputs: ValueRef::object([]),
            outputs: ValueRef::object([]),
            skipped: Arc::from([]),
            outcome: mf_runtime::SnapshotOutcome::Failed,
            error: Some("node crashed".into()),
        },
    );
    let recorded = envelopes.lock().unwrap();
    assert!(recorded.iter().any(|e| matches!(
        &e.event,
        SubAgentEvent::RunFinished { data }
            if data.status == "failed" && data.error.as_deref() == Some("node crashed")
    )));
}

#[test]
fn subagent_scoped_compaction_portal_is_observed_and_isolated_from_parent() {
    use std::path::Path;

    // 1. Root calls researcher.
    // 2. Researcher round 1 reports prompt_tokens=200 (exceeds its scoped context_window=64) and
    //    calls calculator -> triggers researcher's own scoped compaction summary call (#3).
    // 3. Researcher compaction summary call returns compacted notes (tokens 40+10).
    // 4. Researcher round 2 sees compacted summary and calls reviewer.
    // 5. Reviewer round 1 ALSO reports prompt_tokens=200 and calls fact_checker, but reviewer
    //    overrides `portals.compaction = null` so NO compaction occurs inside reviewer.
    // 6. Fact-checker confirms -> reviewer replies -> researcher replies -> root replies.
    let server = Server::start(vec![
        stream_tool_call(
            "Delegating to researcher.",
            "call-researcher",
            "researcher",
            r#"{"task":"Compute 6 * 7"}"#,
        ),
        json_tool_call(
            "Calculating 6 * 7.",
            "call-calc",
            "calculator",
            r#"{"operation":"multiply","left":6.0,"right":7.0}"#,
            200,
            20,
        ),
        json_text("Compacted researcher notes: 6 * 7 = 42.", 40, 10),
        json_tool_call(
            "Asking reviewer to verify 42.",
            "call-reviewer",
            "reviewer",
            r#"{"draft":"6 * 7 = 42"}"#,
            30,
            10,
        ),
        json_tool_call(
            "Checking claim with fact_checker.",
            "call-fact-check",
            "fact_checker",
            r#"{"claim":"6 * 7 = 42"}"#,
            200,
            15,
        ),
        json_text("Confirmed 42.", 25, 5),
        json_text("Approved 42.", 35, 10),
        json_text("Verified 42 after compaction.", 30, 10),
        Reply::stream_text("Final answer: 42."),
    ]);

    let example_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-subagent-flow.json");
    let mut workflow_value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&example_path).unwrap()).unwrap();
    let researcher_node = workflow_value["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|node| node["id"] == "researcher")
        .unwrap();
    researcher_node["config"]["value"]["path"] = json!(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/agent-subagent/researcher.json")
            .to_str()
            .unwrap()
    );
    researcher_node["config"]["portals"] = json!({
        "compaction": {"context_window": 64, "reserve_tokens": 0, "keep_recent_tokens": 0}
    });
    let root = tempfile::tempdir().unwrap();
    let workflow_file = root.path().join("chat-subagent-tight-compaction.json");
    std::fs::write(
        &workflow_file,
        serde_json::to_string_pretty(&workflow_value).unwrap(),
    )
    .unwrap();

    let profile = WorkflowProfile::from_path(
        "subagent-scoped-compaction",
        &workflow_file,
        WorkflowArguments::try_from(json!({
            "params.model": "fixture",
            "params.base_url": server.base_url,
            "params.api_key": "synthetic-private-key"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_titles = false;
    config.automatic_compaction.enabled = true;
    config.automatic_compaction.context_window = Some(100_000);
    config.automatic_compaction.reserve_tokens = 0;
    config.automatic_compaction.keep_recent_tokens = 0;

    let host = ChatHost::open(root.path().join("chat.sqlite"), config).unwrap();
    let session = host
        .database()
        .create_session("subagent-scoped-compaction", None, None)
        .unwrap();

    let (job, _rx) = host
        .submit_stream(&session.id, "Compute 6 * 7 with scoped compaction.")
        .unwrap();
    let turn_id = job.invocation().turn_id.clone();
    let completion = job.join().unwrap();
    assert_eq!(completion.result.final_text(), Some("Final answer: 42."));
    assert_eq!(completion.result.compaction_status(), None);
    assert_eq!(completion.result.usages.len(), 2);

    // Confirm researcher compacted (request index 3 saw the compacted summary),
    // while reviewer did NOT compact (total requests = 9, not 10).
    let requests = server.requests();
    assert_eq!(requests.len(), 9);
    assert!(
        requests[3].body["messages"]
            .to_string()
            .contains("Compacted researcher notes: 6 * 7 = 42."),
        "{}",
        requests[3].body["messages"]
    );

    let runs = host.database().agent_run_tree(&turn_id).unwrap();
    assert_eq!(runs.len(), 3, "{runs:#?}");
    let researcher = &runs[0];
    let reviewer = &runs[1];
    let fact_checker = &runs[2];

    assert_eq!(researcher.agent_name, "researcher");
    assert_eq!(researcher.state, "succeeded");
    // Compaction call is NOT counted as a conversation assistant round, but its tokens are tracked.
    assert_eq!(researcher.assistant_rounds, 3);
    assert_eq!(
        researcher.total_tokens,
        (200 + 20) + (40 + 10) + (30 + 10) + (30 + 10)
    );
    let researcher_page = host
        .database()
        .agent_run_page(&researcher.id, 0..50)
        .unwrap();
    assert_eq!(researcher_page.messages.len(), 5);
    assert!(
        !researcher_page
            .messages
            .iter()
            .any(|msg| format!("{msg:?}").contains("Compacted researcher notes"))
    );

    assert_eq!(reviewer.agent_name, "reviewer");
    assert_eq!(reviewer.assistant_rounds, 2);
    assert_eq!(reviewer.total_tokens, (200 + 15) + (35 + 10));

    assert_eq!(fact_checker.agent_name, "fact_checker");
    assert_eq!(fact_checker.assistant_rounds, 1);
    assert_eq!(fact_checker.total_tokens, 25 + 5);
}
