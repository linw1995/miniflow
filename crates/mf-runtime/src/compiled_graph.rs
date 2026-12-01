use crate::{
    DefinitionId, GraphDescriptionError, GraphObservationSnafu, NodeDefinition, ScopePathEntry,
    ValueType, WorkflowDefinition,
};
use mf_telemetry::identity::WorkflowId;
use serde::{Deserialize, Serialize};
use snafu::ResultExt;
use std::collections::{BTreeMap, BTreeSet};

/// Concrete execution relationships for one compiled graph.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphRelations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeRelations>,
    /// Invocation-local state of a callable Flow, independent of container frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<RootScopeRelations>,
    /// Call-scoped values supplied by the host or an ancestor Flow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portals: Option<PortalScopeRelations>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub streams: BTreeMap<String, crate::OutputReferenceDefinition>,
    /// Assignments to router-local `enables`, keyed by the assignment node.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub router_writes: BTreeMap<DefinitionId, RouterWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// This child is bound from static provenance, not an executable config field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub static_binding: bool,
}

/// Root state does not establish a Loop frame or change observation ancestry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootScopeRelations {
    pub input: DefinitionId,
    pub values: BTreeMap<String, ValueType>,
    pub initial: BTreeMap<String, serde_json::Value>,
    pub writes: BTreeMap<DefinitionId, String>,
}

/// Portals are read-only call-scoped values with no writes or container frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortalScopeRelations {
    pub input: DefinitionId,
    pub values: BTreeMap<String, ValueType>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterWrite {
    pub router: DefinitionId,
    pub routes: Vec<String>,
    pub enables: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeRelations {
    pub input: DefinitionId,
    /// Typed frame values; the shared source supplies its intrinsic `index` separately.
    pub values: BTreeMap<String, ValueType>,
    /// Source variable to receiving owner output. The current frame protocol
    /// preserves variable names; nonidentity mappings are not executable.
    pub state_outputs: BTreeMap<String, String>,
    /// Write instruction node to scope variable.
    pub writes: BTreeMap<DefinitionId, String>,
    pub exits: BTreeSet<DefinitionId>,
}

/// The execution role of a node explicitly named by scope relationships.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeInstruction<'a> {
    RootInput,
    RootWrite(&'a str),
    PortalInput,
    Input,
    Write(&'a str),
    RouterWrite(&'a RouterWrite),
    Exit,
}

impl GraphRelations {
    pub fn instruction(&self, id: &DefinitionId) -> Option<ScopeInstruction<'_>> {
        if let Some(write) = self.router_writes.get(id) {
            return Some(ScopeInstruction::RouterWrite(write));
        }
        if let Some(portals) = &self.portals
            && id == &portals.input
        {
            return Some(ScopeInstruction::PortalInput);
        }
        if let Some(root) = &self.root {
            if id == &root.input {
                return Some(ScopeInstruction::RootInput);
            }
            if let Some(variable) = root.writes.get(id) {
                return Some(ScopeInstruction::RootWrite(variable));
            }
        }
        let scope = self.scope.as_ref()?;
        if id == &scope.input {
            Some(ScopeInstruction::Input)
        } else if let Some(variable) = scope.writes.get(id) {
            Some(ScopeInstruction::Write(variable))
        } else if scope.exits.contains(id) {
            Some(ScopeInstruction::Exit)
        } else {
            None
        }
    }

    pub fn callback_name(&self) -> Option<&str> {
        self.host.as_deref()?.strip_prefix("callback:")
    }

    pub fn is_callable(&self) -> bool {
        self.scope.is_none()
    }
}

impl ScopeRelations {
    pub fn is_stateful(&self) -> bool {
        !self.state_outputs.is_empty()
    }
}

/// Provider-free compiled facts for one scope and its actual executable children.
///
/// Child bindings are authoritative; provider configuration remains opaque and is
/// never inspected to discover additional scopes when reading a compiled graph.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledGraph {
    pub definition: WorkflowDefinition,
    pub execution_order: Vec<DefinitionId>,
    pub relations: GraphRelations,
    pub children: BTreeMap<DefinitionId, BTreeMap<String, CompiledGraph>>,
}

#[derive(Serialize)]
struct GraphIdentity<'a> {
    definition: &'a WorkflowDefinition,
    execution_order: &'a [DefinitionId],
    relations: &'a GraphRelations,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    children: BTreeMap<&'a DefinitionId, BTreeMap<&'a str, GraphIdentity<'a>>>,
}

impl<'a> GraphIdentity<'a> {
    fn new(graph: &'a CompiledGraph) -> Self {
        Self {
            definition: &graph.definition,
            execution_order: &graph.execution_order,
            relations: &graph.relations,
            children: graph
                .children
                .iter()
                .map(|(owner, bindings)| {
                    (
                        owner,
                        bindings
                            .iter()
                            .map(|(name, child)| (name.as_str(), Self::new(child)))
                            .collect(),
                    )
                })
                .collect(),
        }
    }
}

impl CompiledGraph {
    /// A one-way identity projection, not a saved graph or an executable plan.
    pub fn identity_record(&self) -> impl Serialize + '_ {
        GraphIdentity::new(self)
    }

    /// Observation identity for this child binding, independent of provider kind.
    pub fn child_scope_key(&self, owner: &NodeDefinition, binding: &str) -> String {
        self.relations
            .key
            .clone()
            .unwrap_or_else(|| ScopePathEntry::binding_key(owner.id.as_str(), binding))
    }

    /// Identifies all authoritative compiled relationships and child scopes.
    pub fn workflow_id(&self) -> Result<WorkflowId, GraphDescriptionError> {
        let order = self
            .execution_order
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        WorkflowId::from_definition(&self.identity_record(), &order).context(GraphObservationSnafu)
    }
}
