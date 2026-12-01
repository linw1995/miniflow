extern crate mfn_core as _;

use mf_compiler::{
    NodeRegistry, WorkflowDefinition, compile_definition, compile_resolved_definition,
    instantiate_compiled,
};
use mf_runtime::{FlowRuntime, PORTAL_SOURCE_ID, ValueRef};
use serde_json::json;
use std::collections::BTreeMap;

fn portal_flow(version: &str, default: Option<serde_json::Value>) -> serde_json::Value {
    let mut portal = json!({"name": "policy", "type": "object"});
    if let Some(default) = default {
        portal["default"] = default;
    }
    json!({
        "version": version,
        "portals": [portal],
        "nodes": [],
        "outputs": [{"name": "policy", "node": PORTAL_SOURCE_ID, "port": "policy"}]
    })
}

fn definition(value: serde_json::Value) -> WorkflowDefinition {
    serde_json::from_value(value).unwrap()
}

fn portals(
    entries: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) -> BTreeMap<String, ValueRef> {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_string(), ValueRef::from(value)))
        .collect()
}

#[test]
fn the_host_supplies_portals_without_a_source_node_declaration() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let authored = definition(portal_flow("2026-12-02", None));
    let before = authored.clone();
    let compiled = compile_definition(&authored, &registry).unwrap();
    let resolved = compile_resolved_definition(&compiled.graph.definition, &registry).unwrap();
    for plan in [compiled, resolved] {
        assert_eq!(
            plan.graph
                .definition
                .nodes
                .iter()
                .filter(|node| node.id.as_str() == PORTAL_SOURCE_ID)
                .count(),
            1,
            "the compiler supplies exactly one portal source"
        );
        let flow = instantiate_compiled(&plan, &registry).unwrap();
        let mut state = mf_runtime::ExecutionContext::default();
        state.set_portals(portals([("policy", json!({"enabled": true}))]));
        let outputs = FlowRuntime::default()
            .execute_in_context(&flow, &mut state)
            .unwrap();
        assert_eq!(
            serde_json::to_value(outputs).unwrap(),
            json!({"policy": {"enabled": true}})
        );
    }
    assert_eq!(
        authored, before,
        "compilation must not mutate the authoring form"
    );
}

#[test]
fn defaults_cover_absent_providers_and_required_portals_fail_explicitly() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let with_default = definition(portal_flow("2026-12-02", Some(json!({"enabled": false}))));
    let plan = compile_definition(&with_default, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    assert_eq!(
        serde_json::to_value(flow.execute().unwrap()).unwrap(),
        json!({"policy": {"enabled": false}})
    );

    let required = definition(portal_flow("2026-12-02", None));
    let plan = compile_definition(&required, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let error = flow.execute().unwrap_err().to_string();
    assert!(
        error.contains(PORTAL_SOURCE_ID) && error.contains("policy"),
        "a missing required portal must name its source and port: {error}"
    );
}

#[test]
fn supplied_values_are_validated_against_the_declared_type() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let authored = definition(portal_flow("2026-12-02", None));
    let plan = compile_definition(&authored, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut state = mf_runtime::ExecutionContext::default();
    state.set_portals(portals([("policy", json!("text"))]));
    let error = FlowRuntime::default()
        .execute_in_context(&flow, &mut state)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("policy") && error.contains("object"),
        "a mistyped portal must name the portal and its declared type: {error}"
    );
}

#[test]
fn nested_calls_inherit_portals_without_forwarding() {
    let mut registry = NodeRegistry::from_inventory().unwrap();
    let child = definition(portal_flow("2026-12-02", None));
    let compiled = compile_definition(&child, &registry).unwrap();
    let body = compiled.graph.definition.clone();
    let prepared = instantiate_compiled(&compiled, &registry).unwrap();
    registry
        .register_flow(
            "host.child",
            body.clone(),
            mf_runtime::PreparedSubgraph::from_flow(prepared, vec![]),
        )
        .unwrap();
    let caller = definition(json!({
        "version": "2026-12-02",
        "nodes": [{"id": "invoke", "kind": "workflow.call", "config": {
            "flow": "host.child", "body": body
        }}],
        "outputs": [{"name": "policy", "node": "invoke", "port": "policy"}]
    }));
    let plan = compile_resolved_definition(&caller, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    let mut state = mf_runtime::ExecutionContext::default();
    state.set_portals(portals([("policy", json!({"enabled": true}))]));
    let outputs = FlowRuntime::default()
        .execute_in_context(&flow, &mut state)
        .unwrap();
    assert_eq!(
        serde_json::to_value(outputs).unwrap(),
        json!({"policy": {"enabled": true}})
    );
}

#[test]
fn authors_cannot_declare_or_forge_portal_sources() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut authored = portal_flow("2026-12-02", None);
    authored["nodes"] = json!([{"id": PORTAL_SOURCE_ID, "kind": PORTAL_SOURCE_ID, "config": {}}]);
    let error = compile_definition(&definition(authored), &registry).unwrap_err();
    assert!(
        error.to_string().contains("implicit"),
        "authored portal sources must be rejected: {error}"
    );

    let stale =
        compile_definition(&definition(portal_flow("2026-11-28", None)), &registry).unwrap_err();
    assert!(
        stale.to_string().contains("2026-12-02"),
        "portals require their introducing version: {stale}"
    );

    let container = definition(json!({
        "version": "2026-12-02",
        "nodes": [{"id": "scope", "kind": "loop.run", "config": {
            "max_iterations": 1,
            "variables": [{"name": "count", "type": "int", "initial": 0}],
            "body": portal_flow("2026-12-02", None)
        }}]
    }));
    let error = compile_definition(&container, &registry).unwrap_err();
    assert!(
        error.to_string().contains("callable"),
        "container bodies cannot declare portals: {error}"
    );
}
