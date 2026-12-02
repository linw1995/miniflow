use crate::{
    ExecutionContext, FlowNode, Inputs, LoopVariableDefinition, NodeExecutionError, NodeMetadata,
    NodePortContract, NodePorts, NodeResult, NodeValue, Outputs, PortSpec, TaskNode,
    TypedNodeResult, TypedTaskNode, ValueType, encode_typed_result,
};
use snafu::{ResultExt, Snafu, ensure};
use std::collections::BTreeMap;

fn structural_error(message: impl Into<String>) -> NodeExecutionError {
    crate::NodeExecutionFailedSnafu { message }.build()
}

#[derive(Clone, Debug, PartialEq, Eq, Snafu)]
pub enum LoopVariableError {
    #[snafu(display("variables must not be empty"))]
    EmptyVariables,
    #[snafu(display("invalid or reserved variable name `{variable}`"))]
    InvalidVariableName { variable: String },
    #[snafu(display("variable `{variable}`: {source}"))]
    VariableType {
        variable: String,
        source: crate::TypeDescriptorError,
    },
    #[snafu(display("duplicate variable `{variable}`"))]
    DuplicateVariable { variable: String },
}

pub fn loop_variable_types(
    variables: &[LoopVariableDefinition],
) -> Result<BTreeMap<String, ValueType>, LoopVariableError> {
    ensure!(!variables.is_empty(), EmptyVariablesSnafu);
    let mut types = BTreeMap::new();
    for variable in variables {
        ensure!(
            !variable.name.trim().is_empty() && variable.name != "index",
            InvalidVariableNameSnafu {
                variable: &variable.name
            }
        );
        let value_type =
            ValueType::parse_descriptor(&variable.value_type).context(VariableTypeSnafu {
                variable: &variable.name,
            })?;
        ensure!(
            types.insert(variable.name.clone(), value_type).is_none(),
            DuplicateVariableSnafu {
                variable: &variable.name
            }
        );
    }
    Ok(types)
}

struct ScopeSourceNode {
    types: BTreeMap<String, ValueType>,
    root: bool,
}

#[derive(NodeValue)]
#[value(runtime = "crate")]
struct ScopeIndex {
    index: i64,
}

impl NodePortContract for ScopeSourceNode {
    fn ports(&self) -> NodePorts {
        let mut outputs: Vec<_> = self
            .types
            .iter()
            .map(|(name, value_type)| PortSpec::owned(name, value_type.clone(), true))
            .collect();
        if !self.root {
            outputs.extend(ScopeIndex::ports());
        }
        NodePorts {
            inputs: Vec::new(),
            outputs,
        }
    }
}

impl TaskNode for ScopeSourceNode {
    fn supports_success_dependencies(&self) -> bool {
        false
    }
    fn execute(
        &self,
        _: Inputs,
        ctx: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        if self.root {
            ctx.root_values().map(Into::into)
        } else {
            ctx.scope_values().map(Into::into)
        }
    }
}

pub fn prepared_loop_source_types(types: &BTreeMap<String, ValueType>) -> FlowNode {
    prepared_scope_source(crate::LOOP_SOURCE_ID, types)
}

pub fn prepared_scope_source(id: &str, types: &BTreeMap<String, ValueType>) -> FlowNode {
    prepared_source(id, types, false)
}

pub fn prepared_root_source(id: &str, types: &BTreeMap<String, ValueType>) -> FlowNode {
    prepared_source(id, types, true)
}

/// Publishes the call-scoped portals installed by the host or an ancestor Flow.
///
/// A portal with no supplied value falls back to its declared default, or skips
/// its output so a required reader fails explicitly.
pub fn prepared_portal_source(
    id: &str,
    types: &BTreeMap<String, ValueType>,
    defaults: &BTreeMap<String, serde_json::Value>,
) -> FlowNode {
    FlowNode::new(
        id,
        crate::PreparedNode::new(
            PortalSourceNode {
                types: types.clone(),
                defaults: defaults.clone(),
            },
            NodeMetadata::default(),
        )
        .expect("portal source metadata has no port declarations"),
    )
}

struct PortalSourceNode {
    types: BTreeMap<String, ValueType>,
    defaults: BTreeMap<String, serde_json::Value>,
}

impl NodePortContract for PortalSourceNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: Vec::new(),
            outputs: self
                .types
                .iter()
                .map(|(name, value_type)| {
                    PortSpec::owned(name, value_type.clone(), self.defaults.contains_key(name))
                })
                .collect(),
        }
    }
}

impl TaskNode for PortalSourceNode {
    fn supports_success_dependencies(&self) -> bool {
        false
    }
    fn execute(
        &self,
        _: Inputs,
        ctx: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let installed = ctx.portals();
        let mut outputs = Outputs::new();
        let mut skipped = std::collections::BTreeSet::new();
        for (name, value_type) in &self.types {
            let value = installed
                .get(name)
                .cloned()
                .or_else(|| self.defaults.get(name).cloned().map(crate::ValueRef::from));
            let Some(value) = value else {
                skipped.insert(name.clone());
                continue;
            };
            value_type
                .validate_shared(&value)
                .context(crate::node::PortalTypeSnafu {
                    portal: name.as_str(),
                })?;
            outputs.insert(name.clone(), value);
        }
        Ok(NodeResult {
            outputs,
            skipped,
            ..Default::default()
        })
    }
}

fn prepared_source(id: &str, types: &BTreeMap<String, ValueType>, root: bool) -> FlowNode {
    FlowNode::new(
        id,
        crate::PreparedNode::new(
            ScopeSourceNode {
                types: types.clone(),
                root,
            },
            NodeMetadata::default(),
        )
        .expect("scope source metadata has no port declarations"),
    )
}

struct AssignmentNode {
    variable: String,
    value_type: ValueType,
    root: bool,
}

#[derive(NodeValue)]
#[value(runtime = "crate")]
struct AssignmentOutputs {
    done: bool,
}

impl NodePortContract for AssignmentNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: vec![PortSpec::new("value", self.value_type.clone(), true)],
            outputs: AssignmentOutputs::ports(),
        }
    }
}

impl TaskNode for AssignmentNode {
    fn supports_success_dependencies(&self) -> bool {
        false
    }
    fn execute(
        &self,
        mut inputs: Inputs,
        ctx: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let value = inputs
            .remove("value")
            .ok_or_else(|| structural_error("missing assignment value"))?;
        if self.root {
            ctx.stage_root_write(&self.variable, value)?;
        } else {
            ctx.stage_scope_write(&self.variable, value)?;
        }
        encode_typed_result(AssignmentOutputs { done: true }.into())
    }
}

pub fn prepared_loop_assign(id: &str, variable: &str, value_type: ValueType) -> FlowNode {
    prepared_assignment(id, variable, value_type, false)
}

pub fn prepared_root_assign(id: &str, variable: &str, value_type: ValueType) -> FlowNode {
    prepared_assignment(id, variable, value_type, true)
}

struct RouterAssignmentNode {
    router: String,
    routes: Vec<String>,
    enables: Vec<String>,
}

impl NodePortContract for RouterAssignmentNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: vec![PortSpec::new(
                "value",
                ValueType::List(Box::new(ValueType::String)),
                true,
            )],
            outputs: AssignmentOutputs::ports(),
        }
    }
}

impl TaskNode for RouterAssignmentNode {
    fn supports_success_dependencies(&self) -> bool {
        true
    }
    fn execute(
        &self,
        mut inputs: Inputs,
        ctx: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let value = inputs
            .remove("value")
            .ok_or_else(|| structural_error("missing assignment value"))?;
        validate_router_enables(&value, &self.routes)?;
        let source = format!("%{}", self.router);
        let initial = Outputs::from([
            (
                "routes".into(),
                crate::ValueRef::from(serde_json::json!(self.routes)),
            ),
            (
                "enables".into(),
                crate::ValueRef::from(serde_json::json!(self.enables)),
            ),
        ]);
        ctx.node_state(&source, initial);
        ctx.stage_node_write(&source, "enables", value)?;
        encode_typed_result(AssignmentOutputs { done: true }.into())
    }
}

fn validate_router_enables(
    value: &crate::ValueRef,
    routes: &[String],
) -> Result<(), NodeExecutionError> {
    let mut seen = std::collections::BTreeSet::new();
    let valid = value.as_array().is_some_and(|values| {
        values.iter().all(|value| {
            value.as_str().is_some_and(|route| {
                routes.iter().any(|known| known == route) && seen.insert(route)
            })
        })
    });
    ensure!(
        valid,
        crate::NodeExecutionFailedSnafu {
            message: "router enables must be a duplicate-free subset of its routes",
        }
    );
    Ok(())
}

pub fn prepared_router_assign(
    id: &str,
    router: &str,
    routes: Vec<String>,
    enables: Vec<String>,
) -> FlowNode {
    FlowNode::new(
        id,
        crate::PreparedNode::new(
            RouterAssignmentNode {
                router: router.to_owned(),
                routes,
                enables,
            },
            NodeMetadata::default(),
        )
        .expect("router assignment metadata has no port declarations"),
    )
}

fn prepared_assignment(id: &str, variable: &str, value_type: ValueType, root: bool) -> FlowNode {
    FlowNode::new(
        id,
        crate::PreparedNode::new(
            AssignmentNode {
                variable: variable.to_owned(),
                value_type,
                root,
            },
            NodeMetadata::default(),
        )
        .expect("assignment metadata has no port declarations"),
    )
}

struct ExitLoopNode;

#[derive(NodeValue)]
#[value(runtime = "crate")]
struct EmptyValues {}

impl TypedTaskNode for ExitLoopNode {
    fn supports_success_dependencies(&self) -> bool {
        false
    }
    type Input = EmptyValues;
    type Output = EmptyValues;

    fn execute(
        &self,
        _: EmptyValues,
        ctx: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<EmptyValues>, NodeExecutionError> {
        ctx.request_scope_exit()?;
        Ok(EmptyValues {}.into())
    }
}

pub fn prepared_loop_exit(id: &str) -> FlowNode {
    FlowNode::new(
        id,
        crate::PreparedNode::typed_task(ExitLoopNode, NodeMetadata::default())
            .expect("loop exit metadata has no port declarations"),
    )
}
