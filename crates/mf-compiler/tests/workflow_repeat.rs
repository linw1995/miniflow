extern crate mfn_code as _;
extern crate mfn_core as _;

use mf_compiler::{
    NodeRegistry, WorkflowDefinition, compile_definition, instantiate_compiled,
    load_workflow_with_registry, plan_resolved_workflow,
};
use mf_runtime::WorkflowArguments;
use serde_json::{Value, json};

fn pass() -> Value {
    json!({
        "version":"2026-11-29",
        "repeat":{
            "inputs":{"step":"int"},
            "variables":[{"name":"count","type":"int","initial":0}],
            "until":{"variable":"count","operator":"gte","value":48}
        },
        "nodes":[{"id":"advance","kind":"builtin.code","config":{
            "language":"cel","inputs":{"count":"int","step":"int"},"code":{"next":"count + step"}
        },"inputs":{"count":{"$ref":"%loop.count"},"step":{"$ref":"%loop.step"}}}],
        "outputs":[{"name":"count","node":"advance","port":"next"}]
    })
}

fn registry() -> NodeRegistry {
    let inventory = NodeRegistry::from_inventory().unwrap();
    let mut registry = NodeRegistry::default();
    for kind in ["workflow.call", "builtin.code", "builtin.constant"] {
        registry.register(inventory.get(kind).unwrap()).unwrap();
    }
    registry
}

fn run(flow: &mf_runtime::Flow, args: Value) -> Value {
    json!(
        flow.execute_with_inputs(WorkflowArguments::try_from(args).unwrap())
            .unwrap()
    )
}

#[test]
fn root_and_named_flow_drive_the_same_pass_without_a_loop_provider_or_recursion() {
    let registry = registry();
    let definition: WorkflowDefinition = serde_json::from_value(pass()).unwrap();
    assert_eq!(json!(definition), {
        let mut canonical = pass();
        canonical["edges"] = json!([]);
        canonical
    });
    let plan = compile_definition(&definition, &registry).unwrap();
    let flow = instantiate_compiled(&plan, &registry).unwrap();
    assert_eq!(run(&flow, json!({"repeat.step":1})), json!({"count":48}));
    assert_eq!(
        run(&flow, json!({"repeat.step":5,"repeat.count":4})),
        json!({"count":49})
    );

    let directory = tempfile::tempdir().unwrap();
    let mut inherited = pass();
    inherited.as_object_mut().unwrap().remove("version");
    std::fs::write(directory.path().join("pass.json"), inherited.to_string()).unwrap();
    let entry = directory.path().join("main.json");
    std::fs::write(
        &entry,
        json!({"version":"2026-11-29", "flows":{"counter":{"path":"pass.json"}},
            "nodes":[{"id":"walk","kind":"workflow.call","config":{"flow":"counter"}}],
            "outputs":[{"name":"total","node":"walk","port":"count"}]
        })
        .to_string(),
    )
    .unwrap();
    let resolved = load_workflow_with_registry(&entry, &registry).unwrap();
    let plan = plan_resolved_workflow(&resolved).unwrap();
    let body = &plan.graph.children[&"walk".into()]["body"];
    assert!(body.children.is_empty(), "a direct call needs no wrapper");
    assert!(body.relations.scope.as_ref().unwrap().is_stateful());
    assert_eq!(
        run(
            &instantiate_compiled(&plan, &registry).unwrap(),
            json!({"walk.step":1})
        ),
        json!({"total":48})
    );
}

#[test]
fn repeating_flow_values_are_independent_callable_capabilities() {
    let registry = registry();
    let definition = serde_json::from_value(json!({
        "version":"2026-11-29", "nodes":[
            {"id":"counter","kind":"builtin.constant","config":{"type":"flow","value":pass()}},
            {"id":"step","kind":"builtin.constant","config":{"value":3}},
            {"id":"invoke","kind":"workflow.call","config":{
                "inputs":[{"name":"repeat.step","value_type":"int","required":true},
                          {"name":"repeat.count","value_type":"int","required":false}],
                "outputs":[{"name":"count","value_type":"int","required":true}]
            }, "inputs":{"flow":{"$ref":"counter.value"},"repeat.step":{"$ref":"step.value"}}}
        ], "outputs":[{"name":"total","node":"invoke","port":"count"}]
    }))
    .unwrap();
    let plan = compile_definition(&definition, &registry).unwrap();
    assert_eq!(
        run(&instantiate_compiled(&plan, &registry).unwrap(), json!({})),
        json!({"total":48})
    );
}

#[test]
fn a_repeat_cannot_hide_another_frame_inside_an_item_scope() {
    let definition = serde_json::from_value(json!({"version":"2026-11-29", "nodes":[
        {"id":"each", "kind":"builtin.iteration", "config":{"body":{
            "nodes":[{"id":"walk", "kind":"workflow.call", "config":{"flow":"walk", "body":pass()},
                      "inputs":{"step":{"$ref":"%iteration.item"}}}],
            "outputs":[{"name":"result", "node":"walk", "port":"count"}]
        }}}
    ]}))
    .unwrap();
    let error =
        compile_definition(&definition, &NodeRegistry::from_inventory().unwrap()).unwrap_err();
    assert!(
        error.to_string().contains("outside an item scope"),
        "{error}"
    );
}

#[test]
fn repeat_is_versioned_and_only_interpreted_on_a_flow() {
    let mut old = pass();
    old["version"] = json!("2026-11-28");
    assert!(
        serde_json::from_value::<WorkflowDefinition>(old)
            .unwrap_err()
            .to_string()
            .contains("Flow repeat requires")
    );
    let mut node = json!({"version":"2026-11-29","nodes":[{"id":"legacy","kind":"loop.run"}]});
    assert!(
        serde_json::from_value::<WorkflowDefinition>(node.clone())
            .unwrap_err()
            .to_string()
            .contains("declare repeat on the Flow")
    );
    node["version"] = json!("2026-11-28");
    assert!(serde_json::from_value::<WorkflowDefinition>(node).is_ok());
    for invalid in [
        Value::Null,
        json!({"max_iterations":2}),
        json!({"variables":[], "body":{}}),
    ] {
        assert!(
            serde_json::from_value::<WorkflowDefinition>(
                json!({"version":"2026-11-29", "repeat":invalid,"nodes":[]})
            )
            .is_err()
        );
    }
    let data = pass();
    let literal = serde_json::from_value(json!({"version":"2026-11-29", "nodes":[
        {"id":"literal", "kind":"builtin.constant", "config":{"value":data}}
    ], "outputs":[{"name":"literal","node":"literal","port":"value"}]}))
    .unwrap();
    let registry = registry();
    let plan = compile_definition(&literal, &registry).unwrap();
    assert!(plan.graph.children.is_empty());
    assert_eq!(
        run(&instantiate_compiled(&plan, &registry).unwrap(), json!({})),
        json!({"literal":data})
    );
}
