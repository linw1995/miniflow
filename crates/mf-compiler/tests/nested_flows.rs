extern crate mfn_code as _;
extern crate mfn_core as _;
extern crate mfn_llm as _;

#[path = "fixtures/observation_capture.rs"]
mod capture;
mod common;
#[path = "fixtures/controlled_source.rs"]
mod controlled;

use mf_compiler::{NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled};
use mf_runtime::{ExecutionContext, ValueRef, WorkflowArguments};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};

fn graph(nodes: Value, outputs: Value) -> WorkflowDefinition {
    serde_json::from_value(
        json!({"version":"2026-10-25", "dependencies":{}, "nodes":nodes, "outputs":outputs}),
    )
    .unwrap()
}

fn child() -> WorkflowDefinition {
    graph(
        json!([
            {"id":"input","kind":"builtin.parameters","config":{"parameters":{"value":{"type":"string","default":"fallback","secret":true}}}},
            {"id":"echo","kind":"builtin.identity","inputs":{"input":{"$ref":"input.value"}}}
        ]),
        json!([{"name":"value","node":"echo","port":"value"}]),
    )
}

fn call(id: &str, body: &WorkflowDefinition) -> Value {
    json!({"id":id,"kind":"workflow.call","config":{"flow":"child","body":body}})
}

fn iteration_call_graph(body: &WorkflowDefinition, mode: &str) -> WorkflowDefinition {
    let mut invocation = call("invoke", body);
    invocation["inputs"] = json!({"inner.input.value":{"$ref":"%iteration.item"}});
    graph(
        json!([
            {"id":"items","kind":"builtin.constant","config":{"value":["first","second"]}},
            {"id":"each","kind":"builtin.iteration","config":{"mode":mode,"body":{"version":"2026-10-25", "dependencies":{},
                "nodes":[invocation],"outputs": [{"name":"result", "node":"invoke","port":"value"}]
            }},"inputs":{"items":{"$ref":"items.value"}}}
        ]),
        json!([{"name":"results","node":"each","port":"results"}]),
    )
}

#[test]
fn iteration_calls_isolate_item_bindings_and_observe_nested_skips() {
    let mut leaf = child();
    leaf.nodes.extend(serde_json::from_value::<Vec<mf_runtime::NodeDefinition>>(json!([
        {"id":"route","kind":"builtin.if_else","config":{"branches":[{"id":"yes","condition":{"source":{"output":"input.value","path":""},"operator":"eq","value":"first"}}]}},
        {"id":"gated","kind":"builtin.identity"}
    ])).unwrap());
    leaf.edges.push(mf_runtime::EdgeDefinition {
        exclusive: false,
        from_node: "input".into(),
        from_output: "value".into(),
        to_node: "gated".into(),
        to_input: "input".into(),
    });
    leaf.order_edges.push(mf_runtime::OrderEdgeDefinition {
        from_node: "input".into(),
        to_node: "route".into(),
    });
    leaf.control_edges.push(mf_runtime::ControlEdgeDefinition {
        from_node: "route".into(),
        from_output: "yes".into(),
        to_node: "gated".into(),
    });
    leaf.outputs.push(mf_runtime::WorkflowOutputDefinition {
        name: "optional".into(),
        node: "gated".into(),
        port: "value".into(),
        optional: true,
    });
    let body = graph(
        json!([call("inner", &leaf)]),
        json!([{"name":"value","node":"inner","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    for mode in ["sequential", "parallel"] {
        let definition = iteration_call_graph(&body, mode);
        let plan = compile_definition(&definition, &registry).unwrap();
        let harness = capture::Harness::new(true);
        let observation = plan
            .start_observation(&harness.observer(), Default::default())
            .unwrap();
        let output = mf_compiler::execute_compiled(&plan, &registry, Some(observation)).unwrap();
        assert_eq!(
            serde_json::to_value(output).unwrap(),
            json!({"results":["first","second"]})
        );
        let records = harness.records();
        assert!(
            records
                .iter()
                .any(|record| record.event_name == "mf.iteration.node.skipped")
        );
        harness.traces.force_flush().unwrap();
        let spans = harness.spans.get_finished_spans().unwrap();
        for index in 0..2 {
            let item = spans
                .iter()
                .find(|span| {
                    span.name == "mf.iteration.item"
                        && span.attributes.iter().any(|attribute| {
                            attribute.key.as_str() == "mf.iteration.index"
                                && attribute.value.as_str() == index.to_string()
                        })
                })
                .unwrap();
            let child_node = |parent_id, id: &str| {
                let matching: Vec<_> = spans
                    .iter()
                    .filter(|span| {
                        span.name == "mf.node"
                            && span.parent_span_id == parent_id
                            && span.attributes.iter().any(|attribute| {
                                attribute.key.as_str() == "mf.node.id"
                                    && attribute.value.as_str() == id
                            })
                    })
                    .collect();
                assert_eq!(matching.len(), 1, "{mode}: item {index}, node {id}");
                matching[0]
            };
            let child_call = |parent_id, call_id: &str| {
                let matching: Vec<_> = spans
                    .iter()
                    .filter(|span| {
                        span.name == "mf.call"
                            && span.parent_span_id == parent_id
                            && span.attributes.iter().any(|attribute| {
                                attribute.key.as_str() == "mf.call.id"
                                    && attribute.value.as_str() == call_id
                            })
                    })
                    .collect();
                assert_eq!(matching.len(), 1, "{mode}: item {index}, call {call_id}");
                matching[0]
            };
            let invoke = child_node(item.span_context.span_id(), "invoke");
            let invoke_call = child_call(invoke.span_context.span_id(), "invoke");
            let inner = child_node(invoke_call.span_context.span_id(), "inner");
            let inner_call = child_call(inner.span_context.span_id(), "inner");
            assert_eq!(
                inner.span_context.trace_id(),
                invoke.span_context.trace_id()
            );
            for id in ["input", "echo", "route", "gated"] {
                let is_skipped = id == "gated" && index == 1;
                let expected_span = if is_skipped {
                    assert!(
                        !spans.iter().any(|span| {
                            span.name == "mf.node"
                                && span.parent_span_id == inner_call.span_context.span_id()
                                && span.attributes.iter().any(|attribute| {
                                    attribute.key.as_str() == "mf.node.id"
                                        && attribute.value.as_str() == id
                                })
                        }),
                        "{mode}: skipped node {id} in item {index} must not create an mf.node span"
                    );
                    inner_call
                } else {
                    let leaf = child_node(inner_call.span_context.span_id(), id);
                    assert_eq!(leaf.span_context.trace_id(), inner.span_context.trace_id());
                    leaf
                };
                let event_name = if is_skipped {
                    "mf.iteration.node.skipped"
                } else {
                    "mf.iteration.node.started"
                };
                let record = records
                    .iter()
                    .find(|record| {
                        record.event_name == event_name
                            && record.attributes["mf.node.id"] == id
                            && record.attributes["mf.iteration.index"] == index
                    })
                    .unwrap();
                let context = mf_telemetry::iteration::IterationContext::from_json(
                    record.attributes[mf_telemetry::iteration::CONTEXT_ATTRIBUTE]
                        .as_str()
                        .unwrap(),
                )
                .unwrap();
                let description = mf_compiler::describe_compiled(&plan).unwrap();
                let body = description.body(&context.body_path).unwrap();
                assert!(body.nodes.iter().any(|node| node.id == id
                    && node.kind == record.attributes["mf.node.kind"].as_str().unwrap()));
                assert_eq!(context.index.get(), index);
                let trace = record.trace_context.as_ref().unwrap();
                assert_eq!(
                    trace.span_id,
                    expected_span.span_context.span_id().to_string()
                );
                assert_eq!(
                    trace.trace_id,
                    expected_span.span_context.trace_id().to_string()
                );
            }
        }
    }
}

#[test]
fn iteration_calls_can_contain_loop_containers_in_either_preparation_path() {
    let loop_body: WorkflowDefinition = serde_json::from_value(json!({
        "version":"2026-11-11","dependencies":{},
        "nodes":[
            {"id":"input","kind":"builtin.parameters","config":{"parameters":{"value":{"type":"string","secret":false}}}},
            {"id":"repeat","kind":"loop.run","config":{
                "max_iterations":1,
                "variables":[{"name":"value","type":"string"}],
                "body":{
                    "version":"2026-11-11", "dependencies":{},
                    "nodes":[{"id":"noop","kind":"builtin.constant","config":{"value":"looped"}}]
                }
            },"inputs":{"value":{"$ref":"input.value"}}}
        ],
        "outputs":[{"name":"value","node":"repeat","port":"value"}]
    }))
    .unwrap();
    let body = graph(
        json!([call("inner", &loop_body)]),
        json!([{"name":"value","node":"inner","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    for mode in ["sequential", "parallel"] {
        let definition = iteration_call_graph(&body, mode);
        mf_compiler::plan_definition(&definition).unwrap();
        let compiled = compile_definition(&definition, &registry).unwrap();
        let harness = capture::Harness::new(true);
        let observation = compiled
            .start_observation(&harness.observer(), Default::default())
            .unwrap();
        let outputs =
            mf_compiler::execute_compiled(&compiled, &registry, Some(observation)).unwrap();
        assert_eq!(outputs["results"], json!(["first", "second"]));
        let records = harness.records();
        let noop_records: Vec<_> = records
            .iter()
            .filter(|record| {
                record.event_name == "mf.iteration.node.started"
                    && record.attributes.get("mf.node.id") == Some(&json!("noop"))
            })
            .collect();
        assert_eq!(noop_records.len(), 2);
        for record in noop_records {
            let detail = mf_telemetry::iteration::IterationDetailContext::from_json(
                record.attributes[mf_telemetry::iteration::DETAIL_CONTEXT_ATTRIBUTE]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert!(
                detail
                    .body_scope
                    .iter()
                    .any(|entry| matches!(entry, mf_telemetry::event::LoopPathEntry::Loop { loop_id, .. } if loop_id == "repeat"))
            );
        }
        harness.traces.force_flush().unwrap();
        let spans = harness.spans.get_finished_spans().unwrap();
        let passes: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "mf.loop.pass")
            .collect();
        assert_eq!(passes.len(), 2);
        for pass in passes {
            assert!(
                !pass
                    .attributes
                    .iter()
                    .any(|attribute| attribute.key.as_str() == "mf.loop.path")
            );
            let repeat = spans
                .iter()
                .find(|span| span.span_context.span_id() == pass.parent_span_id)
                .unwrap();
            assert_eq!(repeat.name, "mf.node");
            assert!(repeat.attributes.iter().any(|attribute| {
                attribute.key.as_str() == "mf.node.id" && attribute.value.as_str() == "repeat"
            }));
            assert!(spans.iter().any(|span| {
                span.name == "mf.node"
                    && span.parent_span_id == pass.span_context.span_id()
                    && span.attributes.iter().any(|attribute| {
                        attribute.key.as_str() == "mf.node.id" && attribute.value.as_str() == "noop"
                    })
            }));
        }
    }
}

#[test]
fn observed_nested_iteration_emits_child_iteration_context_with_parent_path() {
    let definition: WorkflowDefinition = serde_json::from_value(json!({
        "version":"2026-10-28", "dependencies":{},
        "nodes":[
            {"id":"rows","kind":"builtin.constant","config":{"value":[["a","b"],["c"]]}},
            {"id":"outer","kind":"builtin.iteration","config":{
                "mode":"parallel",
                "body":{
                    "version":"2026-10-28", "dependencies":{},
                    "nodes":[
                        {"id":"inner","kind":"builtin.iteration","config":{
                            "mode":"parallel",
                            "body":{
                                "version":"2026-10-28", "dependencies":{},
                                "nodes":[
                                    {"id":"echo","kind":"builtin.identity","config":{},"inputs":{"input":{"$ref":"%iteration.item"}}}
                                ],
                                "outputs":[{"name":"result","node":"echo","port":"value"}]
                            }
                        },"inputs":{"items":{"$ref":"%iteration.item"}}}
                    ],
                    "outputs":[{"name":"result","node":"inner","port":"results"}]
                }
            },"inputs":{"items":{"$ref":"rows.value"}}}
        ],
        "outputs":[{"name":"results","node":"outer","port":"results"}]
    }))
    .unwrap();
    let registry = NodeRegistry::from_inventory().unwrap();
    let compiled = compile_definition(&definition, &registry).unwrap();
    let description = mf_compiler::describe_compiled(&compiled).unwrap();
    let harness = capture::Harness::new(true);
    let observation = compiled
        .start_observation(&harness.observer(), Default::default())
        .unwrap();
    let outputs = mf_compiler::execute_compiled(&compiled, &registry, Some(observation)).unwrap();
    assert_eq!(outputs["results"], json!([["a", "b"], ["c"]]));
    let echo_records: Vec<_> = harness
        .records()
        .into_iter()
        .filter(|record| {
            record.event_name == "mf.iteration.node.started"
                && record.attributes.get("mf.node.id") == Some(&json!("echo"))
        })
        .collect();
    assert_eq!(echo_records.len(), 3);
    for record in echo_records {
        let context = mf_telemetry::iteration::IterationContext::from_json(
            record.attributes[mf_telemetry::iteration::CONTEXT_ATTRIBUTE]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(context.iteration_path, ["outer", "inner"]);
        assert_eq!(context.parent_path.len(), 1);
        assert_eq!(
            description
                .iteration_scope_definition_path(&context.parent_path)
                .unwrap(),
            ["outer"]
        );
    }
}

fn builtin_echo() -> Result<WorkflowDefinition, mf_runtime::DefinitionParseError> {
    let mut definition = child();
    definition.dependencies.insert(
        "provider".into(),
        serde_json::from_value(
            json!({"package":"test-provider","version":"=1","features":["required"]}),
        )
        .unwrap(),
    );
    Ok(definition)
}

mf_runtime::register_builtin_flow!("echo", builtin_echo);

#[test]
fn builtin_sources_are_resolved_from_linked_providers() {
    let definition: WorkflowDefinition = serde_json::from_value(json!({
        "version":"2026-10-25", "dependencies":{"provider":{"package":"test-provider","version":"=2","features":["selected"],"default-features":false}},
        "flows":{"echo":{"builtin":"mf-compiler.echo"}},
        "nodes":[{"id":"invoke","kind":"workflow.call","config":{"flow":"echo"}}],
        "outputs":[{"name":"value","node":"invoke","port":"value"}]
    })).unwrap();
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    assert_eq!(
        plan.graph.definition.dependencies["provider"]
            .version
            .as_deref(),
        Some("=2")
    );
    assert_eq!(
        plan.graph.definition.dependencies["provider"].features,
        ["required", "selected"]
    );
    assert!(plan.graph.definition.dependencies["provider"].default_features);
    assert_eq!(
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute()
            .unwrap()["value"]
            .as_str(),
        Some("fallback")
    );
    let mut unknown = definition;
    unknown.flows.insert(
        "echo".into(),
        mf_runtime::FlowSource::Builtin {
            builtin: "missing".into(),
        },
    );
    assert!(
        compile_definition(&unknown, &registry)
            .unwrap_err()
            .to_string()
            .contains("unknown built-in Flow")
    );
}

#[test]
fn source_resolution_rejects_unsupported_versions_names_depth_and_stream_modes() {
    let base = graph(json!([call("invoke", &child())]), json!([]));
    let mut old_sources = base.clone();
    old_sources.version = mf_runtime::WorkflowDefinitionVersion::V2026_10_23;
    old_sources.flows.insert(
        "echo".into(),
        mf_runtime::FlowSource::Builtin {
            builtin: "mf-compiler.echo".into(),
        },
    );
    assert!(
        mf_compiler::resolve_flows(&old_sources, None)
            .err()
            .unwrap()
            .to_string()
            .contains("Flow sources require")
    );
    let mut old_call = base.clone();
    old_call.version = mf_runtime::WorkflowDefinitionVersion::V2026_10_23;
    assert!(
        mf_compiler::resolve_flows(&old_call, None)
            .err()
            .unwrap()
            .to_string()
            .contains("Flow calls require")
    );
    assert!(
        serde_json::to_value(&old_call)
            .unwrap_err()
            .to_string()
            .contains("nested flows require")
    );
    let mut old_wire = serde_json::to_value(&base).unwrap();
    old_wire["version"] = json!("2026-10-23");
    assert!(
        serde_json::from_value::<WorkflowDefinition>(old_wire)
            .unwrap_err()
            .to_string()
            .contains("nested flows require")
    );
    let mut blank_source = base.clone();
    blank_source.flows.insert(
        " ".into(),
        mf_runtime::FlowSource::Builtin {
            builtin: "mf-compiler.echo".into(),
        },
    );
    let mut blank_call = base.clone();
    blank_call.nodes[0].config["flow"] = json!("");
    for definition in [blank_source, blank_call] {
        assert!(
            mf_compiler::resolve_flows(&definition, None)
                .err()
                .unwrap()
                .to_string()
                .contains("must not be blank")
        );
    }
    let mut deep = child();
    for _ in 0..=mf_runtime::MAX_CALL_DEPTH {
        deep = graph(json!([call("invoke", &deep)]), json!([]));
    }
    assert!(
        mf_compiler::resolve_flows(&deep, None)
            .err()
            .unwrap()
            .to_string()
            .contains("exceeds sixteen")
    );
    let mut streaming_child = child();
    streaming_child.execution = Some(Default::default());
    let streaming = graph(json!([call("invoke", &streaming_child)]), json!([]));
    assert!(
        mf_compiler::resolve_flows(&streaming, None)
            .err()
            .unwrap()
            .to_string()
            .contains("terminal child interface")
    );
    let delta_child = graph(
        json!([{"id":"model","kind":"builtin.llm","config":{"model":"fixture-model","api_key_env":"MF_NESTED_TEST_KEY"}}]),
        json!([{"name":"delta","node":"model","port":"delta"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let error = compile_definition(
        &graph(json!([call("invoke", &delta_child)]), json!([])),
        &registry,
    )
    .unwrap_err();
    assert!(
        matches!(&error, mf_compiler::WorkflowCompileError::InvalidGraph { definition_id, message }
        if definition_id.as_str() == "invoke"
            && message == "child stream exports require definition version 2026-10-28"),
        "{error:?}"
    );
}

#[test]
fn frozen_plans_and_manifests_reject_missing_corrupt_or_cyclic_call_bodies() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(
        &graph(json!([call("invoke", &child())]), json!([])),
        &registry,
    )
    .unwrap();
    for config in [json!({"flow":1}), json!({"flow":"child"})] {
        let mut corrupt = plan.clone();
        corrupt.graph.definition.nodes[0].config = config;
        assert!(instantiate_compiled(&corrupt, &registry).is_err());
    }
    let mut missing = plan.clone();
    missing.graph.children.clear();
    let error = instantiate_compiled(&missing, &registry).err().unwrap();
    common::assert_receiver_binding_preflight(&error, "invoke");
    let error = missing
        .generate_artifacts(&registry, Default::default())
        .unwrap_err();
    let mf_compiler::PlanError::Compilation { source } = error else {
        panic!("expected generated receiver-binding preflight, got {error:?}");
    };
    common::assert_receiver_binding_preflight(source.as_ref(), "invoke");

    let mut manifest = plan.manifest(&registry).unwrap();
    let description = manifest.description().unwrap();
    manifest.definition.nodes[0]
        .config
        .as_object_mut()
        .unwrap()
        .remove("body");
    // Offline inspection reads the frozen projection, not authoring configuration.
    assert_eq!(
        manifest.description().unwrap().loop_bodies,
        description.loop_bodies
    );
    manifest.validate().unwrap();
    manifest.descriptor.description.loop_bodies[0]
        .execution_order
        .clear();
    assert!(manifest.validate().is_err());
    let mut invalid = plan;
    invalid
        .graph
        .children
        .get_mut(&"invoke".into())
        .unwrap()
        .get_mut("body")
        .unwrap()
        .definition
        .edges
        .push(mf_runtime::EdgeDefinition {
            exclusive: false,
            from_node: "echo".into(),
            from_output: "value".into(),
            to_node: "input".into(),
            to_input: "value".into(),
        });
    assert!(
        invalid
            .generate_artifacts(&registry, Default::default())
            .is_err()
    );
    let error = mf_compiler::describe_compiled(&invalid).unwrap_err();
    assert!(
        matches!(&error, mf_compiler::DescriptionError::DescriptionOrder { path, source }
            if path == &["invoke"]
            && matches!(source.as_ref(), mf_compiler::WorkflowCompileError::ChildGraph {
                definition_id, source,
            } if definition_id.as_str() == "invoke"
                && matches!(source.as_ref(), mf_compiler::WorkflowCompileError::Cycle { path }
                    if path.nodes().iter().map(|id| id.as_str()).eq(["echo", "input", "echo"])))),
        "{error:?}"
    );
}

#[test]
fn compilation_cannot_replace_referenced_sources_with_outputs_or_locks() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent.json");
    let bytes = serde_json::to_vec(&child()).unwrap();
    for name in ["child.json", "parent.lock"] {
        let child_path = root.path().join(name);
        fs::write(&child_path, &bytes).unwrap();
        fs::write(&parent,json!({"version":"2026-10-25","dependencies":{},"flows":{"child":{"path":name}},"nodes":[{"id":"invoke","kind":"workflow.call","config":{"flow":"child"}}]}).to_string()).unwrap();
        let output = if name == "child.json" {
            child_path.clone()
        } else {
            root.path().join("runner")
        };
        let request = mf_compiler::CompileRequest {
            definition: &parent,
            output: &output,
            locked: false,
            build_dir: None,
            support: &mf_compiler::SupportPackages::Registry,
        };
        let error = mf_compiler::compile_project(&request).unwrap_err();
        assert_eq!(error.stage, "output validation");
        assert_eq!(fs::read(&child_path).unwrap(), bytes);
        assert!(!root.path().join("parent.lock.guard").exists());
    }
}

#[test]
fn calls_isolate_bindings_and_preserve_shared_secret_values() {
    let body = child();
    let mut first = call("first", &body);
    first["inputs"] = json!({"input.value":{"$ref":"input.value"}});
    let definition = graph(
        json!([
            {"id":"input","kind":"builtin.parameters","config":{"parameters":{"value":{"type":"string","secret":false}}}},
            first, call("second", &body),
            {"id":"after","kind":"builtin.identity","inputs":{"input":{"$ref":"input.value"}}}
        ]),
        json!([
            {"name":"first","node":"first","port":"value"},
            {"name":"second","node":"second","port":"value"},
            {"name":"after","node":"after","port":"value"}
        ]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let flow = instantiate_compiled(
        &compile_definition(&definition, &registry).unwrap(),
        &registry,
    )
    .unwrap();
    let value = ValueRef::from("secret").into_secret();
    let outputs = flow
        .execute_with_inputs(WorkflowArguments(std::collections::BTreeMap::from([(
            "input.value".into(),
            value.clone(),
        )])))
        .unwrap();
    assert!(outputs["first"].ptr_eq(&value));
    assert!(outputs["after"].ptr_eq(&value));
    assert!(outputs["first"].is_secret());
    assert_eq!(outputs["second"].as_str(), Some("fallback"));
    assert!(outputs["second"].is_secret());
}

#[test]
fn child_secret_contract_redacts_the_call_boundary_before_observation() {
    let definition = graph(
        json!([call("call", &child())]),
        json!([{"name":"value","node":"call","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let manifest = plan.manifest(&registry).unwrap();
    assert!(
        manifest.descriptor.input_schema.inputs["call"]["input.value"]
            .binding
            .secret
    );
    let captures = Arc::new(Mutex::new(Vec::new()));
    let captured = captures.clone();
    let mut context = ExecutionContext::default();
    context.set_workflow_arguments(
        WorkflowArguments::try_from(json!({"call.input.value":"unmarked-credential"})).unwrap(),
    );
    context.set_snapshot_recorder(mf_runtime::SnapshotRecorder::new(move |event| {
        captured.lock().unwrap().push(event)
    }));
    let result = instantiate_compiled(&plan, &registry)
        .unwrap()
        .execute_in_context(&mut context)
        .unwrap();
    assert_eq!(result["value"].as_str(), Some("unmarked-credential"));
    assert!(result["value"].is_secret());
    let captures = captures.lock().unwrap();
    let boundary = captures
        .iter()
        .find(|event| event.node.as_ref() == "call")
        .unwrap();
    assert_eq!(
        boundary.snapshot.inputs["input.value"].as_str(),
        Some("[REDACTED]")
    );
    assert!(
        !serde_json::to_string(&*captures)
            .unwrap()
            .contains("unmarked-credential")
    );
}

#[test]
fn exclusive_call_inputs_retain_child_sensitivity_after_branch_convergence() {
    let mut invocation = call("invoke", &child());
    invocation["inputs"] =
        json!({"input.value":{"exclusive":[{"$ref":"left.value"},{"$ref":"right.value"}]}});
    let mut definition = graph(
        json!([
            {"id":"which","kind":"builtin.constant","config":{"value":true}},
            {"id":"route","kind":"builtin.if_else","config":{"branches":[{"id":"yes","condition":{"source":{"output":"which.value","path":""},"operator":"eq","value":true}}]}},
            {"id":"left","kind":"builtin.constant","config":{"value":"credential"}},
            {"id":"right","kind":"builtin.constant","config":{"value":"other"}}, invocation
        ]),
        json!([{"name":"value","node":"invoke","port":"value"}]),
    );
    definition
        .order_edges
        .push(mf_runtime::OrderEdgeDefinition {
            from_node: "which".into(),
            to_node: "route".into(),
        });
    definition
        .control_edges
        .extend([("yes", "left"), ("else", "right")].map(|(port, node)| {
            mf_runtime::ControlEdgeDefinition {
                from_node: "route".into(),
                from_output: port.into(),
                to_node: node.into(),
            }
        }));
    let registry = NodeRegistry::from_inventory().unwrap();
    let result = instantiate_compiled(
        &compile_definition(&definition, &registry).unwrap(),
        &registry,
    )
    .unwrap()
    .execute()
    .unwrap();
    assert_eq!(result["value"].as_str(), Some("credential"));
    assert!(result["value"].is_secret());
}

#[test]
fn nested_calls_have_distinct_lifecycle_and_redacted_capture_paths() {
    let inner = graph(
        json!([call("inner", &child())]),
        json!([{"name":"value","node":"inner","port":"value"}]),
    );
    let definition = graph(
        json!([call("outer", &inner)]),
        json!([{"name":"value","node":"outer","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let description = mf_compiler::describe_compiled(&plan).unwrap();
    let harness = capture::Harness::new(true);
    let observation = harness
        .observer()
        .start_with_description(description.clone(), Default::default())
        .unwrap();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let recorded = captures.clone();
    ExecutionContext::run(Some(observation), |state| {
        state.set_snapshot_recorder(mf_runtime::SnapshotRecorder::new(move |event| {
            recorded.lock().unwrap().push(event)
        }));
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute_in_context(state)
    })
    .unwrap();
    let events: Vec<_> = harness
        .records()
        .into_iter()
        .filter(|record| record.scope == mf_telemetry::INSTRUMENTATION_SCOPE)
        .map(|record| record.decode().unwrap())
        .collect();
    for event in &events {
        event.validate_for(&description).unwrap();
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.event, mf_telemetry::event::Event::CallStarted { .. }))
            .count(),
        2
    );
    assert!(!events.iter().any(|event| matches!(
        event.event,
        mf_telemetry::event::Event::LoopPassStarted { .. }
    )));
    harness.traces.force_flush().unwrap();
    let spans = harness.spans.get_finished_spans().unwrap();
    let node_span = |id: &str| {
        let matching: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.attributes.iter().any(|attribute| {
                    attribute.key.as_str() == "mf.node.id" && attribute.value.as_str() == id
                })
            })
            .collect();
        assert_eq!(matching.len(), 1, "node {id}");
        matching[0]
    };
    let call_span = |parent_id, call_id: &str| {
        let matching: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.name == "mf.call"
                    && span.parent_span_id == parent_id
                    && span.attributes.iter().any(|attribute| {
                        attribute.key.as_str() == "mf.call.id"
                            && attribute.value.as_str() == call_id
                    })
            })
            .collect();
        assert_eq!(matching.len(), 1, "call {call_id}");
        matching[0]
    };
    for (parent_id, child_id) in [("outer", "inner"), ("inner", "input"), ("inner", "echo")] {
        let parent = node_span(parent_id);
        let call = call_span(parent.span_context.span_id(), parent_id);
        let child = node_span(child_id);
        assert_eq!(parent.name, "mf.node");
        assert_eq!(child.name, "mf.node");
        assert_eq!(child.parent_span_id, call.span_context.span_id());
        assert_eq!(
            child.span_context.trace_id(),
            parent.span_context.trace_id()
        );
    }
    let plain = capture::Harness::new(false);
    let observation = plain
        .observer()
        .start(
            description.workflow_id,
            Default::default(),
            vec![mf_runtime::NodeIdentity {
                id: "outer".into(),
                kind: "workflow.call".into(),
                path: vec![],
            }],
        )
        .unwrap();
    mf_compiler::execute_compiled(&plan, &registry, Some(observation)).unwrap();
    let plain_events: Vec<_> = plain
        .records()
        .into_iter()
        .filter(|record| record.scope == mf_telemetry::INSTRUMENTATION_SCOPE)
        .map(|record| record.decode().unwrap())
        .collect();
    assert_eq!(
        plain_events
            .iter()
            .map(|event| event.sequence.get())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert!(captures.lock().unwrap().iter().any(|event| {
        event.node.as_ref() == "echo"
            && event.scope.len() == 2
            && event
                .scope
                .iter()
                .all(mf_telemetry::event::LoopPathEntry::is_call)
    }));
    assert!(
        !serde_json::to_string(&*captures.lock().unwrap())
            .unwrap()
            .contains("fallback")
    );
}

#[test]
fn local_sources_are_relative_frozen_and_cycle_checked() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("flows")).unwrap();
    fs::create_dir(root.path().join("provider")).unwrap();
    let mut body = child();
    body.dependencies.insert(
        "provider".into(),
        serde_json::from_value(json!({"package":"example-provider","path":"../provider"})).unwrap(),
    );
    let child_path = root.path().join("flows/child.json");
    fs::write(&child_path, serde_json::to_vec(&body).unwrap()).unwrap();
    let parent_path = root.path().join("parent.json");
    fs::write(&parent_path, json!({"version":"2026-10-25","dependencies":{},"flows":{"child":{"path":"flows/child.json"}},"nodes":[{"id":"call","kind":"workflow.call","config":{"flow":"child"}}],"outputs":[{"name":"value","node":"call","port":"value"}]}).to_string()).unwrap();
    let resolved = mf_compiler::load_workflow(&parent_path).unwrap();
    assert_eq!(resolved.sources.len(), 2);
    assert_eq!(
        resolved
            .definition
            .dependencies
            .values()
            .next()
            .unwrap()
            .path
            .as_ref()
            .unwrap(),
        &fs::canonicalize(root.path().join("provider")).unwrap()
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&resolved.definition, &registry).unwrap();
    fs::remove_file(&child_path).unwrap();
    assert_eq!(
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute()
            .unwrap()["value"]
            .as_str(),
        Some("fallback")
    );
    fs::write(&child_path, fs::read(&parent_path).unwrap()).unwrap();
    let mut cyclic: Value = serde_json::from_slice(&fs::read(&child_path).unwrap()).unwrap();
    cyclic["flows"]["child"]["path"] = json!("../parent.json");
    fs::write(&child_path, cyclic.to_string()).unwrap();
    assert!(
        mf_compiler::load_workflow(&parent_path)
            .err()
            .unwrap()
            .to_string()
            .contains("recursive")
    );
}

#[test]
fn missing_inputs_unknown_aliases_and_incompatible_ports_fail_early() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut body = child();
    body.nodes[0].config["parameters"]["value"]
        .as_object_mut()
        .unwrap()
        .remove("default");
    let definition = graph(
        json!([
            {"id":"source","kind":"builtin.constant","config":{"value":1}},
            {"id":"call","kind":"workflow.call","config":{"flow":"child","body":body},"inputs":{"input.value":{"$ref":"source.value"}}}
        ]),
        json!([]),
    );
    let error = compile_definition(&definition, &registry)
        .unwrap_err()
        .to_string();
    assert!(error.contains("string"), "{error}");
    let unknown = graph(
        json!([{"id":"call","kind":"workflow.call","config":{"flow":"missing"}}]),
        json!([]),
    );
    assert!(
        compile_definition(&unknown, &registry)
            .unwrap_err()
            .to_string()
            .contains("unknown Flow alias")
    );
    let mut invalid = graph(
        json!([call("call", &body), {"id":"trigger","kind":"builtin.constant","config":{"value":0}}]),
        json!([]),
    );
    invalid.order_edges.push(mf_runtime::OrderEdgeDefinition {
        from_node: "trigger".into(),
        to_node: "call".into(),
    });
    let error = compile_definition(&invalid, &registry)
        .unwrap_err()
        .to_string();
    assert!(error.contains("input.value"), "{error}");
}

#[test]
fn call_rejects_stdin_and_streaming_children() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let body = graph(
        json!([{"id":"read","kind":"builtin.readline"}]),
        json!([{"name":"line","node":"read","port":"line"}]),
    );
    let definition = graph(json!([call("call", &body)]), json!([]));
    assert!(compile_definition(&definition, &registry).is_err());

    let body = graph(
        json!([{"id":"value", "kind":"builtin.constant", "config":{"value":1}}]),
        json!([]),
    );
    let mut definition = graph(json!([call("call", &body)]), json!([]));
    definition.nodes[0].config["unexpected"] = json!(true);
    // Source selection preserves ordinary fields; only the selected receiver
    // decoder owns their schema and must reject the unknown field.
    let resolved = mf_compiler::resolve_flows_with_registry(&definition, None, &registry).unwrap();
    assert_eq!(
        resolved.definition.nodes[0].config["unexpected"],
        json!(true)
    );
    let error = compile_definition(&definition, &registry).unwrap_err();
    assert!(
        matches!(&error, mf_compiler::WorkflowCompileError::NodeConstruction {
        definition_id, source: mf_runtime::NodeBuildError::InvalidConfiguration { source }, ..
    } if definition_id.as_str() == "call" && source.is_data()),
        "{error:?}"
    );
    assert!(error.to_string().contains("unexpected"));
}

#[test]
fn provider_features_merge_and_source_conflicts_are_rejected() {
    let mut body = child();
    body.dependencies.insert("child_provider".into(), serde_json::from_value(json!({"package":"example-provider","version":"1.0","features":["child"],"default-features":false})).unwrap());
    let mut definition = graph(json!([call("call", &body)]), json!([]));
    definition.dependencies.insert(
        "parent_provider".into(),
        serde_json::from_value(
            json!({"package":"example-provider","version":"1.0","features":["parent"]}),
        )
        .unwrap(),
    );
    let resolved = mf_compiler::resolve_flows(&definition, None).unwrap();
    let dependency = &resolved.definition.dependencies["parent_provider"];
    assert_eq!(dependency.features, ["child", "parent"]);
    assert!(dependency.default_features);
    body.dependencies.get_mut("child_provider").unwrap().version = Some("2.0".into());
    definition.nodes[0].config["body"] = serde_json::to_value(body).unwrap();
    assert!(
        mf_compiler::resolve_flows(&definition, None)
            .err()
            .unwrap()
            .to_string()
            .contains("conflicting provider sources")
    );
}

#[test]
fn generated_calls_match_memory_without_flow_sources() {
    let root = tempfile::tempdir().unwrap();
    let mut body = child();
    body.nodes[0].config["parameters"]["value"]["secret"] = json!(false);
    let inner = graph(
        json!([call("inner", &body)]),
        json!([{"name":"value","node":"inner","port":"value"}]),
    );
    let mut definition = graph(
        json!([call("outer", &inner)]),
        json!([{"name":"value","node":"outer","port":"value"}]),
    );
    definition.dependencies.insert(
        "core".into(),
        serde_json::from_value(
            json!({"package":"mfn-core","path":common::crates_dir().join("builtin-nodes/core")}),
        )
        .unwrap(),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let expected = instantiate_compiled(&plan, &registry)
        .unwrap()
        .execute()
        .unwrap();
    let execution = plan
        .generate_artifacts(&registry, Default::default())
        .unwrap();
    assert!(
        execution
            .rust_source
            .contains("PreparedSubgraph::from_plan")
    );
    assert!(
        !execution
            .rust_source
            .contains("PreparedSubgraph::from_flow")
    );
    let frozen = &execution.manifest;
    assert_eq!(frozen.definition, plan.graph.definition);
    let targets = &execution.manifest.descriptor.node_targets;
    assert_eq!(targets[0].id, "outer");

    let project = root.path().join("build");
    mf_compiler::write_dependency_project(
        &project,
        &plan,
        &mf_compiler::SupportPackages::Local {
            crates_dir: common::crates_dir(),
        },
    )
    .unwrap();
    let build = mf_compiler::cargo_command(&project)
        .args(["build", "--offline"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let output = std::process::Command::new(common::runner_executable(&project, "debug"))
        .current_dir(root.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(actual, serde_json::to_value(expected).unwrap());
}

#[test]
fn call_loop_call_execution_preserves_complete_observation_paths() {
    use mf_telemetry::event::{Event, ScopePathEntry};
    let body = graph(
        json!([{"id":"repeat","kind":"loop.run","config":{
            "max_iterations":1,"variables":[{"name":"value","type":"string"}],
            "body":{"version":"2026-10-25", "dependencies":{}, "nodes":[call("inner", &child())]}
        }}]),
        json!([{"name":"value","node":"repeat","port":"value"}]),
    );
    let definition = graph(
        json!([call("outer", &body)]),
        json!([{"name":"value","node":"outer","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let description = mf_compiler::describe_compiled(&plan).unwrap();
    assert_eq!(
        description.version,
        mf_telemetry::description::WorkflowDescriptionVersion::V2026_11_09
    );
    let harness = capture::Harness::new(true);
    let observation = plan
        .start_observation(&harness.observer(), Default::default())
        .unwrap();
    let output = ExecutionContext::run(Some(observation), |context| {
        context.set_workflow_arguments(
            WorkflowArguments::try_from(json!({"outer.repeat.value":"seed"})).unwrap(),
        );
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute_in_context(context)
    })
    .unwrap();
    assert_eq!(output["value"].as_str(), Some("seed"));
    let events: Vec<_> = harness
        .records()
        .into_iter()
        .map(|record| record.decode().unwrap())
        .collect();
    for event in &events {
        event.validate_for(&description).unwrap();
    }
    let loop_path = vec![
        ScopePathEntry::Call {
            call_id: "outer".into(),
        },
        ScopePathEntry::Loop {
            loop_id: "repeat".into(),
            index: mf_telemetry::Count::ZERO,
        },
    ];
    let mut leaf_path = loop_path.clone();
    leaf_path.push(ScopePathEntry::Call {
        call_id: "inner".into(),
    });
    assert!(events.iter().any(|record| matches!(&record.event,
        Event::LoopPassStarted { path, .. } if path == &loop_path
    )));
    assert!(events.iter().any(|record| matches!(&record.event,
        Event::NodeStarted { node, .. } if node.id == "echo" && node.path == leaf_path
    )));
    assert!(events.iter().any(|record| matches!(&record.event,
        Event::CallFinished { path, .. } if path == &leaf_path
    )));
    harness.traces.force_flush().unwrap();
    let spans = harness.spans.get_finished_spans().unwrap();
    let node_span = |id: &str| {
        let matching: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.attributes.iter().any(|attribute| {
                    attribute.key.as_str() == "mf.node.id" && attribute.value.as_str() == id
                })
            })
            .collect();
        assert_eq!(matching.len(), 1, "node {id}");
        matching[0]
    };
    let call_span = |parent_id, call_id: &str| {
        let matching: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.name == "mf.call"
                    && span.parent_span_id == parent_id
                    && span.attributes.iter().any(|attribute| {
                        attribute.key.as_str() == "mf.call.id"
                            && attribute.value.as_str() == call_id
                    })
            })
            .collect();
        assert_eq!(matching.len(), 1, "call {call_id}");
        matching[0]
    };
    for (parent_id, child_id) in [("outer", "repeat"), ("inner", "input"), ("inner", "echo")] {
        let parent = node_span(parent_id);
        let call = call_span(parent.span_context.span_id(), parent_id);
        let child = node_span(child_id);
        assert_eq!(parent.name, "mf.node");
        assert_eq!(child.name, "mf.node");
        assert_eq!(child.parent_span_id, call.span_context.span_id());
        assert_eq!(
            child.span_context.trace_id(),
            parent.span_context.trace_id()
        );
    }
    let repeat = node_span("repeat");
    let inner = node_span("inner");
    let pass = spans
        .iter()
        .find(|span| {
            span.name == "mf.loop.pass" && span.parent_span_id == repeat.span_context.span_id()
        })
        .unwrap();
    assert_eq!(inner.parent_span_id, pass.span_context.span_id());
    assert!(
        !pass
            .attributes
            .iter()
            .any(|attribute| attribute.key.as_str() == "mf.loop.path")
    );
    assert!(pass.attributes.iter().any(|attribute| {
        attribute.key.as_str() == "mf.loop.id" && attribute.value.as_str() == "repeat"
    }));
    let _ = loop_path;
}

#[test]
fn calls_inside_loops_exceed_former_step_limit_and_respect_cancellation() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut body = child();
    for index in 0..12 {
        body.nodes.push(serde_json::from_value(json!({"id":format!("extra_{index}"),"kind":"builtin.constant","config":{"value":0}})).unwrap());
    }
    let definition: WorkflowDefinition = serde_json::from_value(json!({
        "version":"2026-10-25","dependencies":{},
        "nodes":[{"id":"repeat","kind":"loop.run","config":{
            "max_iterations":1000,"variables":[{"name":"value","type":"string"}],
            "body":{"version":"2026-10-25", "dependencies":{}, "nodes":[call("call", &body)]}
        }}],
        "outputs":[{"name":"value","node":"repeat","port":"value"}]
    }))
    .unwrap();
    let flow = instantiate_compiled(
        &compile_definition(&definition, &registry).unwrap(),
        &registry,
    )
    .unwrap();
    let outputs = flow
        .execute_with_inputs(WorkflowArguments::try_from(json!({"repeat.value":"seed"})).unwrap())
        .unwrap();
    assert_eq!(outputs["value"], json!("seed"));
    let mut context = ExecutionContext::default();
    context.cancellation().cancel(
        mf_runtime::StreamExecutionSnafu {
            message: "cancelled before nested work",
        }
        .build(),
    );
    context.set_workflow_arguments(
        WorkflowArguments::try_from(json!({"repeat.value":"seed"})).unwrap(),
    );
    assert!(flow.execute_in_context(&mut context).is_err());
}

#[test]
fn stream_messages_invoke_terminal_children_with_correlated_lifecycle() {
    let mut body = child();
    body.nodes[0].config["parameters"]["value"]["secret"] = json!(false);
    let mut invocation = call("call", &body);
    invocation["inputs"] = json!({"input.value":{"$ref":"feed.item"}});
    let definition = graph(
        json!([controlled::source(json!("string")), invocation]),
        json!([{"name":"value","node":"call","port":"value"}]),
    );
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    let harness = capture::Harness::new(true);
    let observation = plan
        .start_stream_observation(&harness.observer(), Default::default())
        .unwrap();
    let run = controlled::SourceRun::start(
        mf_compiler::instantiate_stream(&plan, &registry).unwrap(),
        "feed",
        mf_runtime::StreamOptions {
            observation: Some(observation),
            ..Default::default()
        },
    )
    .unwrap();
    run.source.send(json!("first")).unwrap();
    run.source.send(json!("second")).unwrap();
    run.source.close();
    let mut outputs = Vec::new();
    while let Some(output) = run.recv().unwrap() {
        outputs.push(output.outputs["value"].as_str().unwrap().to_owned());
    }
    run.join().unwrap();
    assert_eq!(outputs, ["first", "second"]);
    let records: Vec<_> = harness
        .records()
        .into_iter()
        .filter(|record| record.scope == mf_telemetry::INSTRUMENTATION_SCOPE)
        .map(|record| mf_telemetry::stream::StreamRecord::decode(&record).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.payload,
                mf_telemetry::stream::StreamPayload::Execution(
                    mf_telemetry::event::Event::CallStarted { .. }
                )
            ))
            .count(),
        2,
        "{records:#?}"
    );
    for record in &records {
        record.validate().unwrap();
        if matches!(
            &record.payload,
            mf_telemetry::stream::StreamPayload::Execution(
                mf_telemetry::event::Event::CallStarted { .. }
            )
        ) {
            assert!(
                record
                    .identity
                    .as_ref()
                    .is_some_and(|identity| identity.message.is_some())
            );
        }
    }
    harness.traces.force_flush().unwrap();
    assert!(!harness.spans.get_finished_spans().unwrap().is_empty());
}
