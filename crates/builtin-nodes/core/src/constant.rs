use mf_runtime::{
    FlowBindingSource, FlowBindings, FlowValue, NodeBuildError, NodeConfig, NodeExecutionError,
    NodeFactory, NodeMetadata, NodeRegistration, NodeValue, OutputDerivation, PortSpec,
    PreparedNode, PreparedSubgraph, TypedNodeResult, TypedTaskNode, ValueRef, ValueType,
    deserialize_config,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

pub const KIND: &str = "builtin.constant";

pub fn kind() -> &'static str {
    KIND
}

#[derive(Deserialize)]
struct ConstantConfig {
    value: Value,
}

#[derive(Deserialize)]
enum FlowType {
    #[serde(rename = "flow")]
    Flow,
}

#[derive(NodeConfig)]
#[serde(deny_unknown_fields)]
struct FlowConfig {
    #[serde(rename = "type")]
    value_type: FlowType,
    value: PreparedSubgraph,
    #[serde(default)]
    inputs: BTreeMap<String, Value>,
    #[serde(default)]
    portals: BTreeMap<String, Value>,
}

fn is_flow(config: &Value) -> bool {
    config.get("type").and_then(Value::as_str) == Some("flow")
}

fn flow_parameters(config: &Value) -> BTreeMap<String, Value> {
    if is_flow(config) {
        FlowConfig::flow_parameters(config)
    } else {
        BTreeMap::new()
    }
}

struct ConstantNode {
    value: ValueRef,
}

/// A flow constant publishes both the native capability and its own interface
/// properties. The properties are plain JSON data; the Flow itself stays opaque.
struct FlowConstantNode {
    value: ValueRef,
    properties: ValueRef,
    inputs: Option<mf_runtime::FlowInputConfiguration>,
    portals: Option<mf_runtime::PortalConfiguration>,
}

#[derive(NodeValue)]
struct ConstantInputs {}

#[derive(NodeValue)]
struct ConstantOutputs {
    value: ValueRef,
}

impl mf_runtime::NodePortContract for FlowConstantNode {
    fn ports(&self) -> mf_runtime::NodePorts {
        mf_runtime::NodePorts {
            inputs: Vec::new(),
            outputs: vec![
                PortSpec::new("value", ValueType::Flow, true),
                PortSpec::new("properties", ValueType::Object, true),
            ],
        }
    }
}

impl mf_runtime::TaskNode for FlowConstantNode {
    fn execute(
        &self,
        _inputs: mf_runtime::Inputs,
        context: &mut mf_runtime::ExecutionContext,
    ) -> Result<mf_runtime::NodeResult, NodeExecutionError> {
        let value = if self.inputs.is_none() && self.portals.is_none() {
            self.value.clone()
        } else {
            let flow = match &self.inputs {
                Some(inputs) => inputs.resolve(context)?,
                None => self.value.as_flow().expect("flow constant value").clone(),
            };
            let flow = match &self.portals {
                Some(portals) => flow.bind_portals(portals.resolve(context)?)?,
                None => flow,
            };
            flow.into()
        };
        Ok(mf_runtime::Outputs::from([
            ("value".into(), value),
            ("properties".into(), self.properties.clone()),
        ])
        .into())
    }
}

impl TypedTaskNode for ConstantNode {
    type Input = ConstantInputs;
    type Output = ConstantOutputs;

    fn execute(
        &self,
        _inputs: ConstantInputs,
        _ctx: &mut mf_runtime::ExecutionContext,
    ) -> Result<TypedNodeResult<ConstantOutputs>, NodeExecutionError> {
        Ok(ConstantOutputs {
            value: self.value.clone(),
        }
        .into())
    }
}

fn constant_factory(config: Value) -> Result<PreparedNode, NodeBuildError> {
    if is_flow(&config) {
        return mf_runtime::NodeInvalidSubgraphSnafu {
            message: "a flow constant requires a prepared `value` binding",
        }
        .fail();
    }
    let config: ConstantConfig = deserialize_config(config)?;
    let node = ConstantNode {
        value: config.value.into(),
    };
    let metadata = NodeMetadata {
        output_derivations: vec![OutputDerivation::literal("value", node.value.clone())],
        ..Default::default()
    };
    PreparedNode::typed_task(node, metadata)
}

fn flow_factory(
    _id: &str,
    config: Value,
    flows: BTreeMap<String, PreparedSubgraph>,
) -> Result<PreparedNode, NodeBuildError> {
    let FlowConfig {
        value_type: FlowType::Flow,
        value,
        inputs,
        portals,
    } = FlowConfig::from_config(config, flows)?;
    let value = FlowValue::new(value)?;
    let configured = !inputs.is_empty();
    let inputs = value.configure_inputs(inputs)?;
    let portals = mf_runtime::PortalConfiguration::new(portals)?;
    let mut context_references = inputs.references();
    context_references.extend(portals.references());
    let properties: ValueRef = inputs.properties().into();
    let node = FlowConstantNode {
        value: value.into(),
        properties: properties.clone(),
        inputs: configured.then_some(inputs),
        portals: (!portals.is_empty()).then_some(portals),
    };
    // Native capabilities are never literal evidence: only their known type may
    // be serialized into compiler metadata. Keep the ordinary typed task adapter.
    PreparedNode::new(
        node,
        NodeMetadata {
            context_references,
            output_derivations: vec![
                OutputDerivation::known_type("value", ValueType::Flow),
                OutputDerivation::literal("properties", properties),
            ],
            ..Default::default()
        },
    )
}

inventory::submit! {
    NodeRegistration {
        kind: KIND,
        factory: NodeFactory::WithFlowBindings {
            factory: &NodeFactory::Subgraph {
                scope: None,
                flow_parameters,
                plain: constant_factory,
                prepared: flow_factory,
            },
            bindings: |config| FlowBindings {
                outputs: if is_flow(config) {
                    BTreeMap::from([("value".into(), FlowBindingSource::Child("value".into()))])
                } else {
                    BTreeMap::new()
                },
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{ExecutionContext, Inputs};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn flow_constant_publishes_a_native_value_without_executing_its_body() {
        let executions = Arc::new(AtomicUsize::new(0));
        let effects = executions.clone();
        let body = PreparedSubgraph::new(Vec::new(), Vec::new(), move |_| {
            effects.fetch_add(1, Ordering::SeqCst);
            Ok(Default::default())
        });
        let properties = body.properties();
        let prepared = flow_factory(
            "definition",
            json!({"type":"flow", "value":{"opaque":true}}),
            BTreeMap::from([("value".into(), body)]),
        )
        .unwrap();
        assert!(matches!(
            prepared.execution,
            mf_runtime::NodeExecution::Task(_)
        ));
        assert!(prepared.metadata.stream_outputs.is_empty());
        assert_eq!(
            prepared.metadata.ports.outputs,
            [
                PortSpec::new("value", ValueType::Flow, true),
                PortSpec::new("properties", ValueType::Object, true),
            ]
        );
        assert_eq!(
            prepared.metadata.output_derivations,
            [
                OutputDerivation::known_type("value", ValueType::Flow),
                OutputDerivation::literal("properties", properties),
            ]
        );
        assert_eq!(
            mf_runtime::NodeContract::from(&prepared.metadata).ports,
            prepared.metadata.ports
        );
        let task = prepared.execution.as_task_node().unwrap();
        let mut context = ExecutionContext::default();
        let first = task.execute(Inputs::new(), &mut context).unwrap();
        let second = task.execute(Inputs::new(), &mut context).unwrap();
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        assert!(first.outputs["value"].ptr_eq(&second.outputs["value"]));
        let flow = first.outputs["value"].as_flow().unwrap();
        assert_eq!(flow, second.outputs["value"].as_flow().unwrap());
        assert_eq!(
            first.outputs["properties"],
            json!({
                "callable": false, "startup": null,
                "parameters": [], "allowed": {}, "required": [],
                "input_schema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false},
                "plain": false,
                "outputs": [], "streams": [], "stdin": {},
            })
        );
        flow.invoke("call", Default::default(), &mut context)
            .unwrap();
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_an_explicit_top_level_flow_type_authorizes_the_flat_value_field() {
        let registry = mf_runtime::NodeRegistry::from_inventory().unwrap();
        let registration = registry.get(KIND).unwrap();
        let sources = [
            json!({"path":"./B.json"}),
            json!({"version":"2026-10-28", "dependencies":{}, "nodes":[]}),
        ];
        for source in sources {
            let config = json!({"type":"flow", "value":source});
            assert_eq!(
                registration.flow_parameters(&config),
                BTreeMap::from([("value".into(), source.clone())])
            );
            assert!(registration.instantiate(config).is_err());

            for value in [source, json!({"type":"flow", "value":{"path":"./B.json"}})] {
                let ordinary = json!({"value":value});
                assert!(registration.flow_parameters(&ordinary).is_empty());
                let prepared = registration.instantiate(ordinary).unwrap();
                assert_eq!(
                    prepared.metadata.output_derivations,
                    [OutputDerivation::literal("value", value.clone())]
                );
                let result = prepared
                    .execution
                    .as_task_node()
                    .unwrap()
                    .execute(Inputs::new(), &mut ExecutionContext::default())
                    .unwrap();
                assert_eq!(result.outputs["value"], value);
            }
        }
    }

    #[test]
    fn flow_constant_uses_the_exact_prepared_value_and_strict_configuration() {
        let registry = mf_runtime::NodeRegistry::from_inventory().unwrap();
        let registration = registry.get(KIND).unwrap();
        let config = json!({"type":"flow", "value":{"path":"./B.json"}});
        let body = || PreparedSubgraph::new(Vec::new(), Vec::new(), |_| Ok(Default::default()));
        for flows in [
            BTreeMap::new(),
            BTreeMap::from([("body".into(), body())]),
            BTreeMap::from([("value".into(), body()), ("extra".into(), body())]),
        ] {
            assert!(
                registration
                    .instantiate_subgraphs("constant", config.clone(), flows)
                    .is_err()
            );
        }
        for invalid in [
            json!({"type":"flow", "value":null}),
            json!({"type":"flow", "value":{}, "unexpected":true}),
        ] {
            assert!(
                flow_factory(
                    "constant",
                    invalid,
                    BTreeMap::from([("value".into(), body())])
                )
                .is_err()
            );
        }
        registration
            .instantiate_subgraphs(
                "constant",
                config,
                BTreeMap::from([("value".into(), body())]),
            )
            .unwrap();
    }

    #[test]
    fn flow_constant_binds_scoped_portals_with_and_without_configured_inputs() {
        let schema: mf_runtime::WorkflowInputSchema = serde_json::from_value(json!({
            "inputs": {"params": {"name": {"type": "string", "required": true}}},
            "stdin": {}
        }))
        .unwrap();
        let body = || {
            PreparedSubgraph::new(
                Vec::new(),
                vec![
                    PortSpec::new("portals", ValueType::Object, true),
                    PortSpec::new("name", ValueType::String, false),
                ],
                |context| {
                    let mut outputs = mf_runtime::Outputs::from([(
                        "portals".into(),
                        ValueRef::object(
                            context
                                .portals()
                                .iter()
                                .map(|(k, v)| (k.as_str().into(), v.clone())),
                        ),
                    )]);
                    if let Some(name) = context.workflow_arguments().0.get("params.name") {
                        outputs.insert("name".into(), name.clone());
                    }
                    Ok(outputs)
                },
            )
            .with_input_schema(schema.clone())
        };

        assert!(
            flow_factory(
                "constant",
                json!({"type": "flow", "value": {}, "portals": {" ": 1}}),
                BTreeMap::from([("value".into(), body())]),
            )
            .is_err()
        );

        let source = mf_runtime::FlowNode {
            definition_id: "cfg".into(),
            node: (),
            metadata: mf_runtime::NodePorts {
                inputs: vec![],
                outputs: vec![
                    PortSpec::new("policy", ValueType::Object, true),
                    PortSpec::new("name", ValueType::String, true),
                ],
            }
            .into(),
            output_keys: Default::default(),
        };
        let mut context = ExecutionContext::for_message(
            &source,
            mf_runtime::Outputs::from([
                ("policy".into(), json!({"window": 128}).into()),
                ("name".into(), json!("alpha").into()),
            ])
            .into(),
        )
        .unwrap();
        context.set_portals(BTreeMap::from([("host".into(), json!("root").into())]));

        // Portals only (no configured inputs).
        let portals_only = flow_factory(
            "constant",
            json!({
                "type": "flow",
                "value": {},
                "portals": {"policy": {"$ref": "cfg.policy"}}
            }),
            BTreeMap::from([("value".into(), body())]),
        )
        .unwrap();
        assert_eq!(
            portals_only.metadata.context_references,
            vec![mf_runtime::ContextReference::new(
                "cfg.policy",
                "portals.policy"
            )]
        );
        let published = portals_only
            .execution
            .as_task_node()
            .unwrap()
            .execute(Inputs::new(), &mut context)
            .unwrap();
        let outputs = published.outputs["value"]
            .as_flow()
            .unwrap()
            .invoke(
                "call",
                mf_runtime::WorkflowArguments(Inputs::from([(
                    "name".into(),
                    json!("manual").into(),
                )])),
                &mut context,
            )
            .unwrap();
        assert_eq!(
            outputs["portals"],
            json!({"host": "root", "policy": {"window": 128}})
        );
        assert_eq!(outputs["name"], json!("manual"));

        // Both inputs and portals configured together.
        let combined = flow_factory(
            "constant",
            json!({
                "type": "flow",
                "value": {},
                "inputs": {"name": {"$ref": "cfg.name"}},
                "portals": {"policy": {"$ref": "cfg.policy"}}
            }),
            BTreeMap::from([("value".into(), body())]),
        )
        .unwrap();
        assert_eq!(
            combined.metadata.context_references,
            vec![
                mf_runtime::ContextReference::new("cfg.name", "inputs.params.name"),
                mf_runtime::ContextReference::new("cfg.policy", "portals.policy"),
            ]
        );
        let published = combined
            .execution
            .as_task_node()
            .unwrap()
            .execute(Inputs::new(), &mut context)
            .unwrap();
        let outputs = published.outputs["value"]
            .as_flow()
            .unwrap()
            .invoke("call", Default::default(), &mut context)
            .unwrap();
        assert_eq!(
            outputs["portals"],
            json!({"host": "root", "policy": {"window": 128}})
        );
        assert_eq!(outputs["name"], json!("alpha"));
    }
}
