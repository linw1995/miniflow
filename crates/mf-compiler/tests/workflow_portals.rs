#[cfg(feature = "codegen")]
mod common;
extern crate mfn_core as _;

use mf_compiler::{
    ExecutionContext, NodeRegistry, WorkflowDefinition, compile_definition,
    compile_resolved_definition, instantiate_compiled,
};
use mf_runtime::{CompiledGraph, PORTAL_SOURCE_ID, ValueRef};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn portal_flow(default: Option<Value>) -> Value {
    let mut portal = json!({"name": "policy", "type": "object"});
    if let Some(default) = default {
        portal["default"] = default;
    }
    json!({
        "version": "2026-12-02", "portals": [portal],
        "nodes": [{"id": "read", "kind": "builtin.identity", "inputs": {"input": {"$ref": "%portal.policy"}}}],
        "outputs": [
            {"name": "policy", "node": "%portal", "port": "policy"},
            {"name": "observed", "node": "read", "port": "value"}
        ]
    })
}

fn definition(value: Value) -> WorkflowDefinition {
    serde_json::from_value(value).unwrap()
}

#[test]
fn the_host_supplies_portals_without_a_source_node_declaration() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let authored = definition(portal_flow(Some(json!({"enabled": false}))));
    assert_eq!(
        definition(serde_json::to_value(&authored).unwrap()),
        authored
    );
    let compiled = compile_definition(&authored, &registry).unwrap();
    let resolved = compile_resolved_definition(&compiled.graph.definition, &registry).unwrap();
    for plan in [compiled, resolved] {
        assert_eq!(
            plan.graph
                .definition
                .nodes
                .iter()
                .filter(|n| n.id.as_str() == PORTAL_SOURCE_ID)
                .count(),
            1
        );
        let flow = instantiate_compiled(&plan, &registry).unwrap();
        assert!(!flow.input_schema().inputs.contains_key(PORTAL_SOURCE_ID));
        let supplied = ValueRef::from(json!({"enabled": true})).into_secret();
        let mut context = ExecutionContext::default();
        context.set_portals(BTreeMap::from([("policy".into(), supplied.clone())]));
        let outputs = flow.execute_in_context(&mut context).unwrap();
        assert!(outputs["policy"].ptr_eq(&supplied));
        assert_eq!(outputs["observed"], supplied);
        assert!(outputs["observed"].is_secret());

        context.set_portals(BTreeMap::new());
        let outputs = flow.execute_in_context(&mut context).unwrap();
        assert_eq!(outputs["observed"], json!({"enabled": false}));
        assert!(!outputs["observed"].is_secret());
    }
    assert!(
        authored
            .nodes
            .iter()
            .all(|n| n.id.as_str() != PORTAL_SOURCE_ID)
    );
}

#[test]
fn absent_portals_skip_only_their_own_outputs() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut value = portal_flow(None);
    value["portals"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "label", "type": {"nullable": "string"}, "default": null}));
    value["outputs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "label", "node": "%portal", "port": "label"}));
    value["outputs"][1]["optional"] = json!(true);
    let run = |value| {
        let plan = compile_definition(&definition(value), &registry).unwrap();
        instantiate_compiled(&plan, &registry).unwrap().execute()
    };
    let error = run(value.clone()).unwrap_err().to_string();
    assert!(
        error.contains("skipped output")
            && error.contains(PORTAL_SOURCE_ID)
            && error.contains("policy"),
        "{error}"
    );
    value["outputs"][0]["optional"] = json!(true);
    assert_eq!(
        serde_json::to_value(run(value).unwrap()).unwrap(),
        json!({"label": null})
    );
}

#[test]
fn supplied_values_are_validated_against_the_declared_type() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let plan = compile_definition(&definition(portal_flow(None)), &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut state = ExecutionContext::default();
    state.set_portals(BTreeMap::from([(
        "policy".into(),
        ValueRef::from(json!("text")),
    )]));
    let error = flow.execute_in_context(&mut state).unwrap_err().to_string();
    assert!(
        error.contains("policy") && error.contains("object"),
        "{error}"
    );
}

#[test]
fn nested_calls_inherit_portals_without_forwarding() {
    let mut registry = NodeRegistry::from_inventory().unwrap();
    let mut child = portal_flow(None);
    child["variables"] = json!([{"name": "count", "type": "int", "initial": 1}]);
    let compiled = compile_definition(&definition(child), &registry).unwrap();
    let prepared = instantiate_compiled(&compiled, &registry).unwrap();
    let body = compiled.graph.definition;
    registry
        .register_flow(
            "host.child",
            body.clone(),
            mf_runtime::PreparedSubgraph::from_flow(prepared, vec![]),
        )
        .unwrap();
    let caller = definition(json!({
        "version": "2026-12-02",
        "nodes": [{"id": "repeat", "kind": "loop.run", "config": {
            "max_iterations": 1, "variables": [{"name": "seen", "type": "object", "initial": {}}],
            "body": {
                "nodes": [{"id": "invoke", "kind": "workflow.call", "config": {"flow": "host.child", "body": body}}],
                "outputs": [{"name": "seen", "node": "invoke", "port": "observed"}]
            }
        }}],
        "outputs": [{"name": "value", "node": "repeat", "port": "seen"}]
    }));
    let plan = compile_resolved_definition(&caller, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut state = ExecutionContext::default();
    state.set_portals(BTreeMap::from([(
        "policy".into(),
        ValueRef::from(json!({"enabled": true})),
    )]));
    assert_eq!(
        flow.execute_in_context(&mut state).unwrap()["value"],
        json!({"enabled": true})
    );
}

#[test]
fn portal_prefix_is_implicit_only_in_a_declaring_scope() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let value = definition(json!({
        "version": "2026-11-28", "nodes": [
            {"id": "%portal.old", "kind": "builtin.constant", "config": {"value": 7}},
            {"id": "read", "kind": "builtin.identity", "inputs": {"input": {"$ref": "%portal.old.value"}}}
        ], "outputs": [{"name": "v", "node": "read", "port": "value"}]
    }));
    let plan = compile_definition(&value, &registry).unwrap();
    assert_eq!(
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute()
            .unwrap()["v"],
        json!(7)
    );
}

#[test]
fn authors_cannot_forge_portals_or_declare_them_outside_a_finite_flow() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let reject = |value, expected| {
        let error = compile_definition(&definition(value), &registry)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "expected {expected:?}: {error}");
    };
    for (id, kind) in [
        ("%portal", "%portal"),
        ("other", "%portal"),
        ("%portal", "builtin.identity"),
    ] {
        let mut value = portal_flow(None);
        value["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": id, "kind": kind}));
        reject(value, "scope sources are implicit");
    }
    let mut value = portal_flow(None);
    value["version"] = json!("2026-11-28");
    reject(value, "require definition version 2026-12-02");
    let empty = json!({"version":"2026-12-02", "portals": [], "nodes": []});
    assert!(
        serde_json::from_value::<WorkflowDefinition>(empty)
            .unwrap_err()
            .to_string()
            .contains("portals must not be empty")
    );

    let mut value = portal_flow(None);
    value["edges"] = json!([{"from_node": "%portal", "to_node": "read"}]);
    reject(value, "success");
    let mut value = portal_flow(None);
    value["execution"] = json!({});
    reject(value, "finite callable Flow");
    let mut value = portal_flow(None);
    value["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "lines", "kind": "builtin.readline"}));
    value["outputs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "line", "node": "lines", "port": "line"}));
    reject(value, "finite callable Flow");
    let container = json!({
        "version": "2026-12-02", "nodes": [{"id": "scope", "kind": "loop.run", "config": {
            "max_iterations": 1, "variables": [{"name": "count", "type": "int", "initial": 0}], "body": portal_flow(None)
        }}]
    });
    reject(container, "container bodies cannot declare them");
}

#[test]
fn execution_and_inspection_reject_the_same_invalid_portal_relations() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut value = portal_flow(None);
    value["variables"] = json!([{"name": "count", "type": "int", "initial": 0}]);
    // An independent predecessor keeps the canonical order unchanged when adding incoming edges.
    value["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "!seed", "kind": "builtin.constant", "config": {"value": 1}}));
    let plan = compile_definition(&definition(value), &registry).unwrap();
    let reject = |mutate: fn(&mut CompiledGraph), expected: &str| {
        let mut changed = plan.clone();
        mutate(&mut changed.graph);
        for error in [
            instantiate_compiled(&changed, &registry)
                .err()
                .expect("execution must reject the invalid portal")
                .to_string(),
            mf_runtime::describe_graph(&changed.graph)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(error.contains(expected), "expected {expected:?}: {error}");
        }
    };
    reject(
        |g| g.definition.portals.clear(),
        "both a declaration and a portal relation",
    );
    reject(
        |g| g.relations.portals = None,
        "both a declaration and a portal relation",
    );
    reject(
        |g| g.relations.portals.as_mut().unwrap().input = "read".into(),
        "canonical synthetic %portal",
    );
    reject(
        |g| {
            g.definition
                .nodes
                .iter_mut()
                .find(|n| n.id.as_str() == PORTAL_SOURCE_ID)
                .unwrap()
                .config = json!({"unexpected": true})
        },
        "canonical synthetic %portal",
    );
    reject(
        |g| {
            g.relations
                .portals
                .as_mut()
                .unwrap()
                .defaults
                .insert("policy".into(), json!(42));
        },
        "default value for portal `policy`",
    );
    reject(
        |g| {
            g.relations
                .root
                .as_mut()
                .unwrap()
                .writes
                .insert(PORTAL_SOURCE_ID.into(), "count".into());
        },
        "another instruction",
    );
    reject(
        |g| {
            let child = g.clone();
            g.children.insert(
                PORTAL_SOURCE_ID.into(),
                BTreeMap::from([("body".into(), child)]),
            );
        },
        "child graph",
    );
    reject(
        |g| {
            g.definition.edges.push(mf_runtime::EdgeDefinition {
                from_node: "!seed".into(),
                from_output: "value".into(),
                to_node: PORTAL_SOURCE_ID.into(),
                to_input: "x".into(),
                exclusive: false,
            })
        },
        "portal source cannot have incoming dependencies",
    );
    reject(
        |g| {
            g.definition
                .control_edges
                .push(mf_runtime::ControlEdgeDefinition {
                    from_node: "!seed".into(),
                    from_output: "value".into(),
                    to_node: PORTAL_SOURCE_ID.into(),
                })
        },
        "portal source cannot have incoming dependencies",
    );
    reject(
        |g| {
            g.definition
                .order_edges
                .push(mf_runtime::OrderEdgeDefinition {
                    from_node: "!seed".into(),
                    to_node: PORTAL_SOURCE_ID.into(),
                })
        },
        "portal source cannot have incoming dependencies",
    );
}

#[cfg(feature = "codegen")]
#[test]
fn generated_portals_match_memory_without_sources() {
    use mf_compiler::{CompileRequest, SupportPackages, compile_project};
    use std::{fs, process::Command};

    let registry = NodeRegistry::from_inventory().unwrap();
    let mut parent = portal_flow(Some(json!({"parent": true})));
    parent["dependencies"] = json!({"core": {"package": "mfn-core", "path": common::crates_dir().join("builtin-nodes/core")}});
    parent["nodes"].as_array_mut().unwrap().push(json!({
        "id": "child", "kind": "workflow.call", "config": {"flow": "child", "body": portal_flow(Some(json!({"child": true})))}
    }));
    parent["outputs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "nested", "node": "child", "port": "observed"}));
    let plan = compile_definition(&definition(parent.clone()), &registry).unwrap();
    let artifacts = plan
        .generate_artifacts(&registry, Default::default())
        .unwrap();
    assert!(artifacts.rust_source.contains("prepared_portal_source"));
    let expected = serde_json::to_value(
        instantiate_compiled(&plan, &registry)
            .unwrap()
            .execute()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        expected,
        json!({"policy": {"parent": true}, "observed": {"parent": true}, "nested": {"child": true}})
    );

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("portals.json");
    let binary = directory.path().join("runner");
    fs::write(&path, parent.to_string()).unwrap();
    compile_project(&CompileRequest {
        definition: &path,
        output: &binary,
        locked: false,
        build_dir: Some(&directory.path().join("build")),
        support: &SupportPackages::Local {
            crates_dir: common::crates_dir(),
        },
    })
    .unwrap();
    fs::remove_file(path).unwrap();
    let output = Command::new(binary).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        expected
    );
}

#[test]
fn scoped_portals_work_across_static_dynamic_router_and_parallel_iteration() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let child = json!({
        "version": "2026-12-02",
        "portals": [
            {"name": "policy", "type": {"nullable": "object"}, "default": null},
            {"name": "host", "type": "string", "default": "missing"}
        ],
        "nodes": [
            {
                "id": "pair",
                "kind": "builtin.object",
                "config": {
                    "fields": {
                        "policy": {"nullable": "object"},
                        "host": "string"
                    }
                },
                "inputs": {
                    "policy": {"$ref": "%portal.policy"},
                    "host": {"$ref": "%portal.host"}
                }
            }
        ],
        "outputs": [{"name": "observed", "node": "pair", "port": "value"}]
    });

    let caller = definition(json!({
        "version": "2026-12-02",
        "portals": [{"name": "policy", "type": {"nullable": "object"}, "default": null}],
        "nodes": [
            {
                "id": "cfg",
                "kind": "builtin.constant",
                "config": {"value": {"window": 32}}
            },
            {
                "id": "static_override",
                "kind": "workflow.call",
                "config": {
                    "flow": "child",
                    "body": child,
                    "portals": {"policy": {"$ref": "cfg.value"}}
                }
            },
            {
                "id": "flow_bound",
                "kind": "builtin.constant",
                "config": {
                    "type": "flow",
                    "value": child,
                    "portals": {"policy": {"window": 64}}
                }
            },
            {
                "id": "dynamic_inherit_bound",
                "kind": "workflow.call",
                "config": {
                    "inputs": [],
                    "outputs": [{"name": "observed", "value_type": {"map": "any"}, "required": true}]
                },
                "inputs": {"flow": {"$ref": "flow_bound.value"}}
            },
            {
                "id": "dynamic_override_bound",
                "kind": "workflow.call",
                "config": {
                    "inputs": [],
                    "outputs": [{"name": "observed", "value_type": {"map": "any"}, "required": true}],
                    "portals": {"policy": null}
                },
                "inputs": {"flow": {"$ref": "flow_bound.value"}}
            },
            {
                "id": "route_name",
                "kind": "builtin.constant",
                "config": {"value": "tool"}
            },
            {
                "id": "empty_args",
                "kind": "builtin.constant",
                "config": {"value": {}}
            },
            {
                "id": "tool_map",
                "kind": "builtin.object",
                "config": {"fields": {"tool": "flow"}},
                "inputs": {"tool": {"$ref": "flow_bound.value"}}
            },
            {
                "id": "router",
                "kind": "builtin.router",
                "config": {"routes": ["tool"]},
                "inputs": {
                    "route": {"$ref": "route_name.value"},
                    "arguments": {"$ref": "empty_args.value"},
                    "flows": {"$ref": "tool_map.value"}
                }
            },
            {
                "id": "windows",
                "kind": "builtin.constant",
                "config": {"value": [{"window": 11}, {"window": 22}, {"window": 33}]}
            },
            {
                "id": "parallel_items",
                "kind": "builtin.iteration",
                "config": {
                    "mode": "parallel",
                    "body": {
                        "version": "2026-12-02",
                        "nodes": [
                            {
                                "id": "item_policy",
                                "kind": "builtin.identity",
                                "inputs": {"input": {"$ref": "%iteration.item"}}
                            },
                            {
                                "id": "item_call",
                                "kind": "workflow.call",
                                "config": {
                                    "flow": "child",
                                    "body": child,
                                    "portals": {"policy": {"$ref": "item_policy.value"}}
                                }
                            }
                        ],
                        "edges": [{"from_node": "item_policy", "to_node": "item_call"}],
                        "outputs": [{"name": "result", "node": "item_call", "port": "observed"}]
                    }
                },
                "inputs": {"items": {"$ref": "windows.value"}}
            },
            {
                "id": "parent_after",
                "kind": "builtin.identity",
                "inputs": {"input": {"$ref": "%portal.policy"}}
            }
        ],
        "edges": [
            {"from_node": "cfg", "to_node": "static_override"},
            {"from_node": "static_override", "to_node": "parent_after"},
            {"from_node": "dynamic_override_bound", "to_node": "parent_after"}
        ],
        "outputs": [
            {"name": "static_override", "node": "static_override", "port": "observed"},
            {"name": "dynamic_inherit_bound", "node": "dynamic_inherit_bound", "port": "observed"},
            {"name": "dynamic_override_bound", "node": "dynamic_override_bound", "port": "observed"},
            {"name": "router_bound", "node": "router", "port": "result"},
            {"name": "parallel_items", "node": "parallel_items", "port": "results"},
            {"name": "parent_after", "node": "parent_after", "port": "value"}
        ]
    }));

    let plan = compile_definition(&caller, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut context = ExecutionContext::default();
    context.set_portals(BTreeMap::from([
        ("host".into(), ValueRef::from("root-host")),
        ("policy".into(), ValueRef::from(json!({"window": 999}))),
    ]));
    let outputs = flow.execute_in_context(&mut context).unwrap();
    assert_eq!(
        outputs["static_override"],
        json!({"host": "root-host", "policy": {"window": 32}})
    );
    assert_eq!(
        outputs["dynamic_inherit_bound"],
        json!({"host": "root-host", "policy": {"window": 64}})
    );
    assert_eq!(
        outputs["dynamic_override_bound"],
        json!({"host": "root-host", "policy": null})
    );
    assert_eq!(
        outputs["router_bound"],
        json!({"outputs": {"observed": {"host": "root-host", "policy": {"window": 64}}}})
    );
    assert_eq!(
        outputs["parallel_items"],
        json!([
            {"host": "root-host", "policy": {"window": 11}},
            {"host": "root-host", "policy": {"window": 22}},
            {"host": "root-host", "policy": {"window": 33}}
        ])
    );
    assert_eq!(outputs["parent_after"], json!({"window": 999}));
    assert_eq!(context.portals()["policy"], json!({"window": 999}));
}

#[test]
fn scoped_portal_templates_require_explicit_producer_dependencies() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let child = portal_flow(Some(json!({"default": true})));
    let unordered = definition(json!({
        "version": "2026-12-02",
        "nodes": [
            {"id": "cfg", "kind": "builtin.constant", "config": {"value": {"window": 16}}},
            {
                "id": "call",
                "kind": "workflow.call",
                "config": {
                    "flow": "child",
                    "body": child,
                    "portals": {"policy": {"$ref": "cfg.value"}}
                }
            }
        ],
        "outputs": [{"name": "observed", "node": "call", "port": "observed"}]
    }));
    let error = compile_definition(&unordered, &registry)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("cfg.value") && error.contains("portals.policy"),
        "{error}"
    );
}
