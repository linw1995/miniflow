mod assert;
mod batch;
mod call;
mod call_input;
mod condition;
mod constant;
mod identity;
mod if_else;
mod iteration;
mod loop_declaration;
mod object;
mod parameters;
mod readline;
mod router;

pub use assert::KIND as ASSERT_KIND;
pub use batch::KIND as BATCH_KIND;
pub use call::CallBuildError;
pub use call_input::{CallInputBuildError, CallInputError};
pub use constant::{KIND as CONSTANT_KIND, kind as constant_kind};
pub use identity::{
    IdentityInputs, IdentityOutputs, KIND as IDENTITY_KIND, kind as identity_kind, prepare_identity,
};
pub use if_else::KIND as IF_ELSE_KIND;
pub use iteration::{
    IterationInputs, IterationNode, IterationOutputs, IterationValidationError,
    KIND as ITERATION_KIND,
};
pub use loop_declaration::{KIND as LOOP_KIND, LoopBuildError};
pub use object::{KIND as OBJECT_KIND, ObjectBuildError, ObjectExecutionError};
pub use parameters::KIND as PARAMETERS_KIND;
pub use router::{KIND as ROUTER_KIND, RouterBuildError};

/// All node kinds registered by `mfn-core`.
pub const KINDS: &[&str] = &[
    ASSERT_KIND,
    BATCH_KIND,
    mf_runtime::CALL_KIND,
    CONSTANT_KIND,
    IDENTITY_KIND,
    IF_ELSE_KIND,
    ITERATION_KIND,
    LOOP_KIND,
    OBJECT_KIND,
    PARAMETERS_KIND,
    "builtin.readline",
    ROUTER_KIND,
];

/// Registers only `mfn-core`'s built-in node kinds into `registry`, without pulling in
/// unrelated provider crates that may also be linked into the current process.
pub fn register_into(
    registry: &mut mf_runtime::NodeRegistry,
) -> Result<(), mf_runtime::NodeRegistryError> {
    for registration in inventory::iter::<mf_runtime::NodeRegistration> {
        if KINDS.contains(&registration.kind) {
            registry.register(registration)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{Inputs, NodeRegistry, OutputDerivation, ValueType};
    use serde_json::json;

    #[test]
    fn one_package_preserves_constant_and_identity_values() {
        let registry = NodeRegistry::from_inventory().unwrap();
        for value in [json!(null), json!({"nested": [true, 42, "text"]})] {
            let constant = registry
                .get(CONSTANT_KIND)
                .unwrap()
                .instantiate(json!({"value": value}))
                .unwrap();
            let identity = registry
                .get(IDENTITY_KIND)
                .unwrap()
                .instantiate(json!({}))
                .unwrap();
            let produced = constant
                .execution
                .as_task_node()
                .expect("expected task execution")
                .execute(Inputs::new(), &mut mf_runtime::ExecutionContext::default())
                .unwrap()
                .outputs;
            let result = identity
                .execution
                .as_task_node()
                .expect("expected task execution")
                .execute(
                    Inputs::from([("input".into(), produced["value"].clone())]),
                    &mut mf_runtime::ExecutionContext::default(),
                )
                .unwrap()
                .outputs;
            assert_eq!(result["value"], value);
            assert!(result["value"].ptr_eq(&produced["value"]));
        }
    }

    #[test]
    fn core_nodes_expose_literal_and_forwarding_evidence() {
        let registry = NodeRegistry::from_inventory().unwrap();
        for (value, expected) in [
            (json!(42), ValueType::Int64),
            (json!(null), ValueType::Null),
            (
                json!([{"count": 1}, {"count": 2}]),
                ValueType::List(Box::new(ValueType::Map(Box::new(ValueType::Int64)))),
            ),
        ] {
            let registration = registry.get(CONSTANT_KIND).unwrap();
            let node = registration.instantiate(json!({"value": value})).unwrap();
            let ports = &node.metadata.ports;
            assert_eq!(ports.outputs[0].value_type, ValueType::Any);
            assert_eq!(ValueType::infer_json(&value), expected);
            assert_eq!(
                node.metadata.output_derivations,
                vec![OutputDerivation::literal("value", value)]
            );
            ports
                .validate_derivations("constant", &node.metadata.output_derivations)
                .unwrap();
        }

        let registration = registry.get(IDENTITY_KIND).unwrap();
        let node = registration.instantiate(json!({})).unwrap();
        let ports = &node.metadata.ports;
        assert_eq!(ports.inputs.len(), 1);
        assert_eq!(ports.inputs[0].name, "input");
        assert_eq!(ports.inputs[0].value_type, ValueType::Any);
        assert!(ports.inputs[0].required);
        assert_eq!(ports.outputs[0].value_type, ValueType::Any);
        assert_eq!(
            node.metadata.output_derivations,
            vec![OutputDerivation::forward_input("value", "input")]
        );
        ports
            .validate_derivations("identity", &node.metadata.output_derivations)
            .unwrap();
    }

    #[test]
    fn kinds_list_matches_all_inventory_registrations() {
        let mut expected: Vec<_> = NodeRegistry::from_inventory()
            .unwrap()
            .iter()
            .map(|reg| reg.kind)
            .collect();
        expected.sort();
        let mut declared = KINDS.to_vec();
        declared.sort();
        assert_eq!(declared, expected);

        let mut core_only = NodeRegistry::default();
        register_into(&mut core_only).unwrap();
        let mut registered: Vec<_> = core_only.iter().map(|reg| reg.kind).collect();
        registered.sort();
        assert_eq!(registered, expected);
    }
}
