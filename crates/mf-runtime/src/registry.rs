use crate::NodeRegistration;
use snafu::Snafu;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Keeps application-owned Flow definitions discoverable without compiler dependencies on providers.
pub struct BuiltinFlowRegistration {
    package: &'static str,
    name: &'static str,
    pub definition: fn() -> Result<crate::WorkflowDefinition, crate::DefinitionParseError>,
}

impl BuiltinFlowRegistration {
    #[doc(hidden)]
    pub const fn new(
        package: &'static str,
        name: &'static str,
        definition: fn() -> Result<crate::WorkflowDefinition, crate::DefinitionParseError>,
    ) -> Self {
        Self {
            package,
            name,
            definition,
        }
    }
}

/// Registers a local Flow name under the calling Cargo package's namespace.
#[macro_export]
macro_rules! register_builtin_flow {
    ($name:expr, $definition:path $(,)?) => {
        $crate::__submit_builtin_flow! {
            $crate::BuiltinFlowRegistration::new(env!("CARGO_PKG_NAME"), $name, $definition)
        }
    };
}

inventory::collect!(BuiltinFlowRegistration);

#[derive(Debug, Snafu)]
pub enum BuiltinFlowRegistryError {
    #[snafu(display("built-in Flow name must not be blank"))]
    BlankName,
    #[snafu(display("built-in Flow local name `{name}` must not contain a namespace separator"))]
    QualifiedLocalName { name: String },
    #[snafu(display("built-in Flow `{name}` is registered more than once"))]
    DuplicateName { name: String },
}

#[derive(Default)]
pub struct BuiltinFlowRegistry {
    registrations: BTreeMap<String, &'static BuiltinFlowRegistration>,
}

impl BuiltinFlowRegistry {
    pub fn from_inventory() -> Result<Self, BuiltinFlowRegistryError> {
        Self::from_registrations(inventory::iter::<BuiltinFlowRegistration>)
    }

    pub fn get(&self, name: &str) -> Option<&'static BuiltinFlowRegistration> {
        self.registrations.get(name).copied()
    }

    /// Iterates registered names in sorted order without running definition factories.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &'static BuiltinFlowRegistration)> + '_ {
        self.registrations
            .iter()
            .map(|(name, registration)| (name.as_str(), *registration))
    }

    fn from_registrations(
        registrations: impl IntoIterator<Item = &'static BuiltinFlowRegistration>,
    ) -> Result<Self, BuiltinFlowRegistryError> {
        let mut registry = Self::default();
        for registration in registrations {
            snafu::ensure!(!registration.name.trim().is_empty(), BlankNameSnafu);
            snafu::ensure!(
                !registration.name.contains('.'),
                QualifiedLocalNameSnafu {
                    name: registration.name
                }
            );
            let name = format!("{}.{}", registration.package, registration.name);
            snafu::ensure!(
                registry
                    .registrations
                    .insert(name.clone(), registration)
                    .is_none(),
                DuplicateNameSnafu { name }
            );
        }
        Ok(registry)
    }
}

#[derive(Debug, Snafu)]
pub enum NodeRegistryError {
    #[snafu(display("host Flow name must not be blank"))]
    BlankFlowName,
    #[snafu(display("host Flow `{name}` is registered more than once"))]
    DuplicateFlow { name: String },
    #[snafu(display("node kind `{kind}` is registered more than once"))]
    DuplicateKind { kind: String },
    #[snafu(display("node kind `{kind}` is missing from the linked plugin bundle"))]
    MissingKind { kind: String },
    #[snafu(display("node kind `{kind}` is linked but absent from the selected plugin bundle"))]
    UnexpectedKind { kind: String },
    #[snafu(display("node kind `{kind}` is reserved for workflow control"))]
    ReservedKind { kind: String },
}

/// A frozen Flow whose execution is supplied by the application host.
pub struct RegisteredFlow {
    pub definition: crate::WorkflowDefinition,
    pub body: crate::PreparedSubgraph,
}

impl std::fmt::Debug for RegisteredFlow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegisteredFlow")
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

/// A dynamically registered node provider (such as an out-of-process Node Actor proxy).
pub trait DynamicNodeProvider: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> &str;
    fn instantiate(
        &self,
        config: serde_json::Value,
    ) -> Result<crate::PreparedNode, crate::NodeBuildError>;
}

/// Either a statically linked inventory registration or a dynamic provider (e.g. Node Actor).
#[derive(Clone, Copy, Debug)]
pub enum ResolvedNodeProvider<'a> {
    Static(&'static NodeRegistration),
    Dynamic(&'a Arc<dyn DynamicNodeProvider>),
}

/// Owned provider handle retained by reusable operator factories (e.g. callable stream subgraphs).
#[derive(Clone, Debug)]
pub enum OwnedNodeProvider {
    Static(&'static NodeRegistration),
    Dynamic(Arc<dyn DynamicNodeProvider>),
}

impl OwnedNodeProvider {
    pub fn as_ref(&self) -> ResolvedNodeProvider<'_> {
        match self {
            Self::Static(reg) => ResolvedNodeProvider::Static(reg),
            Self::Dynamic(provider) => ResolvedNodeProvider::Dynamic(provider),
        }
    }
}

impl<'a> ResolvedNodeProvider<'a> {
    pub fn to_owned(self) -> OwnedNodeProvider {
        match self {
            Self::Static(reg) => OwnedNodeProvider::Static(reg),
            Self::Dynamic(provider) => OwnedNodeProvider::Dynamic(Arc::clone(provider)),
        }
    }

    pub fn kind(&self) -> &str {
        match self {
            Self::Static(reg) => reg.kind,
            Self::Dynamic(provider) => provider.kind(),
        }
    }

    pub fn accepts_subgraphs(&self) -> bool {
        match self {
            Self::Static(reg) => reg.accepts_subgraphs(),
            Self::Dynamic(_) => false,
        }
    }

    pub fn subgraph_scope(&self) -> Option<crate::SubgraphScope> {
        match self {
            Self::Static(reg) => reg.subgraph_scope(),
            Self::Dynamic(_) => None,
        }
    }

    pub fn flow_parameters(
        &self,
        config: &serde_json::Value,
    ) -> BTreeMap<String, serde_json::Value> {
        match self {
            Self::Static(reg) => reg.flow_parameters(config),
            Self::Dynamic(_) => BTreeMap::new(),
        }
    }

    pub fn compiled_bindings(&self, config: &serde_json::Value) -> BTreeSet<String> {
        match self {
            Self::Static(reg) => reg.compiled_bindings(config),
            Self::Dynamic(_) => BTreeSet::new(),
        }
    }

    pub fn validate_flow_parameters(
        &self,
        node: &crate::NodeDefinition,
        inherited_version: crate::WorkflowDefinitionVersion,
    ) -> Result<BTreeMap<String, crate::WorkflowDefinition>, crate::NodeBuildError> {
        match self {
            Self::Static(reg) => reg.validate_flow_parameters(node, inherited_version),
            Self::Dynamic(_) => Ok(BTreeMap::new()),
        }
    }

    pub fn instantiate(
        &self,
        config: serde_json::Value,
    ) -> Result<crate::PreparedNode, crate::NodeBuildError> {
        match self {
            Self::Static(reg) => reg.instantiate(config),
            Self::Dynamic(provider) => provider.instantiate(config),
        }
    }

    pub fn instantiate_subgraphs(
        &self,
        id: &str,
        config: serde_json::Value,
        arguments: BTreeMap<String, crate::PreparedSubgraph>,
    ) -> Result<crate::PreparedNode, crate::NodeBuildError> {
        match self {
            Self::Static(reg) => reg.instantiate_subgraphs(id, config, arguments),
            Self::Dynamic(provider) => crate::NodeInvalidSubgraphSnafu {
                message: format!(
                    "node `{}` does not accept prepared Flow arguments",
                    provider.kind()
                ),
            }
            .fail(),
        }
    }
}

#[derive(Debug, Default)]
pub struct NodeRegistry {
    registrations: BTreeMap<&'static str, &'static NodeRegistration>,
    dynamic: BTreeMap<String, Arc<dyn DynamicNodeProvider>>,
    flows: BTreeMap<String, RegisteredFlow>,
    callbacks: BTreeMap<Vec<String>, (String, crate::callback::HostCallback)>,
}

impl NodeRegistry {
    /// Install only the selected artifact's declared call sites. A composed embedded
    /// child can have an additional definition prefix in its parent's observation graph.
    pub fn bind_callbacks(
        &mut self,
        sites: &crate::callback::CallbackSites,
        prefix: &[String],
        callbacks: &crate::callback::HostCallbacks,
    ) -> Result<(), crate::callback::CallbackError> {
        let mut bindings = BTreeMap::new();
        for (name, callback) in callbacks {
            let path = sites.get(name).ok_or_else(|| {
                crate::callback::ProtocolSnafu {
                    reason: "callback not declared by the workflow",
                }
                .build()
            })?;
            let path = [prefix, path].concat();
            snafu::ensure!(
                !self.callbacks.contains_key(&path)
                    && bindings
                        .insert(path, (name.clone(), callback.clone()))
                        .is_none(),
                crate::callback::ProtocolSnafu {
                    reason: "callback site already bound"
                }
            );
        }
        self.callbacks.extend(bindings);
        Ok(())
    }

    pub fn bind_callback_body(
        &self,
        path: &[String],
        name: &str,
        body: crate::PreparedSubgraph,
    ) -> crate::PreparedSubgraph {
        match self.callbacks.get(path) {
            Some((binding, handler)) if binding == name => body.with_callback(handler.clone()),
            _ => body,
        }
    }

    /// Binds a named, frozen Flow to a host executor without requiring its node providers.
    /// The executor may be shared by multiple call sites and must isolate per-call state.
    pub fn register_flow(
        &mut self,
        name: impl Into<String>,
        definition: crate::WorkflowDefinition,
        body: crate::PreparedSubgraph,
    ) -> Result<(), NodeRegistryError> {
        let name = name.into();
        snafu::ensure!(!name.trim().is_empty(), BlankFlowNameSnafu);
        snafu::ensure!(!self.flows.contains_key(&name), DuplicateFlowSnafu { name });
        self.flows.insert(name, RegisteredFlow { definition, body });
        Ok(())
    }

    pub fn flow(&self, name: &str) -> Option<&RegisteredFlow> {
        self.flows.get(name)
    }

    /// Adds a node kind to this registry without submitting it to the linked inventory.
    pub fn register(
        &mut self,
        registration: &'static NodeRegistration,
    ) -> Result<(), NodeRegistryError> {
        snafu::ensure!(
            !matches!(
                registration.kind,
                crate::EXIT_LOOP_KIND
                    | crate::LOOP_SOURCE_ID
                    | crate::ASSIGN_KIND
                    | crate::ROOT_SOURCE_ID
                    | crate::PORTAL_SOURCE_ID
            ),
            ReservedKindSnafu {
                kind: registration.kind
            }
        );
        snafu::ensure!(
            !self.dynamic.contains_key(registration.kind),
            DuplicateKindSnafu {
                kind: registration.kind
            }
        );
        let std::collections::btree_map::Entry::Vacant(entry) =
            self.registrations.entry(registration.kind)
        else {
            return DuplicateKindSnafu {
                kind: registration.kind,
            }
            .fail();
        };
        entry.insert(registration);
        Ok(())
    }

    /// Registers a dynamically backed node provider (such as an out-of-process Node Actor).
    pub fn register_dynamic(
        &mut self,
        provider: Arc<dyn DynamicNodeProvider>,
    ) -> Result<(), NodeRegistryError> {
        let kind = provider.kind();
        snafu::ensure!(
            !matches!(
                kind,
                crate::EXIT_LOOP_KIND
                    | crate::LOOP_SOURCE_ID
                    | crate::ASSIGN_KIND
                    | crate::ROOT_SOURCE_ID
                    | crate::PORTAL_SOURCE_ID
            ),
            ReservedKindSnafu { kind }
        );
        snafu::ensure!(
            !self.registrations.contains_key(kind) && !self.dynamic.contains_key(kind),
            DuplicateKindSnafu { kind }
        );
        self.dynamic.insert(kind.to_owned(), provider);
        Ok(())
    }

    pub fn from_inventory() -> Result<Self, NodeRegistryError> {
        Self::from_registrations(inventory::iter::<NodeRegistration>)
    }

    pub fn get(&self, kind: &str) -> Option<&'static NodeRegistration> {
        self.registrations.get(kind).copied()
    }

    /// Resolves either a statically registered or dynamically backed node provider.
    pub fn resolve(&self, kind: &str) -> Option<ResolvedNodeProvider<'_>> {
        if let Some(registration) = self.registrations.get(kind) {
            return Some(ResolvedNodeProvider::Static(registration));
        }
        self.dynamic.get(kind).map(ResolvedNodeProvider::Dynamic)
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static NodeRegistration> + '_ {
        self.registrations.values().copied()
    }

    /// Includes empty callbacks for plain kinds so bootstrap can distinguish unknown kinds.
    #[expect(
        clippy::type_complexity,
        reason = "Receiver callbacks use standard maps."
    )]
    pub fn flow_extractors(
        &self,
    ) -> BTreeMap<String, fn(&serde_json::Value) -> BTreeMap<String, serde_json::Value>> {
        let mut extractors: BTreeMap<_, _> = self
            .iter()
            .map(|registration| {
                let extractor: fn(&serde_json::Value) -> BTreeMap<String, serde_json::Value> =
                    match registration.factory.base() {
                        crate::NodeFactory::Subgraph {
                            flow_parameters, ..
                        } => flow_parameters,
                        _ => |_| BTreeMap::new(),
                    };
                (registration.kind.to_owned(), extractor)
            })
            .collect();
        for kind in self.dynamic.keys() {
            extractors.insert(kind.clone(), |_| BTreeMap::new());
        }
        extractors
    }

    pub fn flow_bindings(
        &self,
    ) -> BTreeMap<String, fn(&serde_json::Value) -> crate::flow_bindings::FlowBindings> {
        self.iter()
            .filter_map(|registration| match registration.factory {
                crate::NodeFactory::WithFlowBindings { bindings, .. } => {
                    Some((registration.kind.to_owned(), bindings))
                }
                _ => None,
            })
            .collect()
    }

    /// Declared child-frame semantics for every provider that accepts Flow parameters.
    pub fn subgraph_scopes(&self) -> BTreeMap<String, crate::SubgraphScope> {
        self.iter()
            .filter_map(|registration| {
                registration
                    .subgraph_scope()
                    .map(|scope| (registration.kind.to_owned(), scope))
            })
            .collect()
    }

    fn from_registrations(
        registrations: impl IntoIterator<Item = &'static NodeRegistration>,
    ) -> Result<Self, NodeRegistryError> {
        let mut registry = Self::default();

        for registration in registrations {
            registry.register(registration)?;
        }

        Ok(registry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inputs, NodeBuildError, NodeExecutionError, Outputs, TaskNode, ValueType};
    use serde_json::Value;

    struct FirstTestNode;

    fn builtin_definition() -> Result<crate::WorkflowDefinition, crate::DefinitionParseError> {
        crate::WorkflowDefinition::from_json(
            r#"{"version":"2026-10-23","dependencies":{},"nodes":[]}"#,
        )
    }

    #[test]
    fn builtin_catalog_rejects_duplicate_and_blank_names() {
        static REGISTRATIONS: std::sync::LazyLock<[BuiltinFlowRegistration; 5]> =
            std::sync::LazyLock::new(|| {
                [
                    BuiltinFlowRegistration::new("first-package", "flow", builtin_definition),
                    BuiltinFlowRegistration::new("first-package", "flow", builtin_definition),
                    BuiltinFlowRegistration::new("first-package", " ", builtin_definition),
                    BuiltinFlowRegistration::new("second-package", "flow", builtin_definition),
                    BuiltinFlowRegistration::new(
                        "first-package",
                        "other-package.flow",
                        builtin_definition,
                    ),
                ]
            });
        let [first, duplicate, blank, other_package, qualified] = &*REGISTRATIONS;
        assert!(matches!(
            BuiltinFlowRegistry::from_registrations([first, duplicate]),
            Err(BuiltinFlowRegistryError::DuplicateName { name }) if name == "first-package.flow"
        ));
        assert!(matches!(
            BuiltinFlowRegistry::from_registrations([blank]),
            Err(BuiltinFlowRegistryError::BlankName)
        ));
        assert!(matches!(
            BuiltinFlowRegistry::from_registrations([qualified]),
            Err(BuiltinFlowRegistryError::QualifiedLocalName { .. })
        ));
        let registry = BuiltinFlowRegistry::from_registrations([first, other_package]).unwrap();
        assert!(registry.get("missing").is_none());
        assert!(registry.get("flow").is_none());
        assert!(registry.get("second-package.flow").is_some());
        assert!(
            (registry.get("first-package.flow").unwrap().definition)()
                .unwrap()
                .nodes
                .is_empty()
        );
    }

    impl TaskNode for FirstTestNode {
        fn execute(
            &self,
            _inputs: Inputs,
            _ctx: &mut crate::ExecutionContext,
        ) -> Result<crate::NodeResult, NodeExecutionError> {
            Ok(Outputs::new().into())
        }
    }

    struct SecondTestNode;

    impl TaskNode for SecondTestNode {
        fn execute(
            &self,
            _inputs: Inputs,
            _ctx: &mut crate::ExecutionContext,
        ) -> Result<crate::NodeResult, NodeExecutionError> {
            Ok(Outputs::new().into())
        }
    }

    fn first_factory(_config: Value) -> Result<crate::PreparedNode, NodeBuildError> {
        let node = FirstTestNode;
        let metadata = crate::NodeMetadata::new(crate::NodePorts {
            inputs: vec![],
            outputs: vec![],
        });
        Ok(crate::PreparedNode::from_parts(
            crate::NodeExecution::Task(Box::new(node)),
            metadata,
        ))
    }

    fn second_factory(_config: Value) -> Result<crate::PreparedNode, NodeBuildError> {
        let node = SecondTestNode;
        let metadata = crate::NodeMetadata::new(crate::NodePorts {
            inputs: vec![],
            outputs: vec![crate::PortSpec::new("value", ValueType::Any, false)],
        });
        Ok(crate::PreparedNode::from_parts(
            crate::NodeExecution::Task(Box::new(node)),
            metadata,
        ))
    }

    static FIRST: NodeRegistration = NodeRegistration {
        kind: "test.duplicate",
        factory: crate::NodeFactory::Plain(first_factory),
    };

    static SECOND: NodeRegistration = NodeRegistration {
        kind: "test.duplicate",
        factory: crate::NodeFactory::Plain(second_factory),
    };

    static RESERVED: NodeRegistration = NodeRegistration {
        kind: crate::EXIT_LOOP_KIND,
        factory: crate::NodeFactory::Plain(first_factory),
    };

    #[test]
    fn plain_factory_rejects_prepared_subgraphs() {
        assert!(!FIRST.accepts_subgraphs());
        let arguments = BTreeMap::from([(
            "selected".into(),
            crate::PreparedSubgraph::new(Vec::new(), Vec::new(), |_| Ok(Outputs::new())),
        )]);
        let error = FIRST
            .instantiate_subgraphs("node", Value::Null, arguments)
            .err()
            .unwrap();
        assert!(matches!(
            error,
            NodeBuildError::InvalidSubgraph { message }
                if message == "node `test.duplicate` does not accept prepared Flow arguments"
        ));
    }

    #[test]
    fn subgraph_scopes_report_only_declared_child_frames() {
        let value = Box::leak(Box::new(NodeRegistration {
            kind: "test.value-flow",
            factory: crate::NodeFactory::Subgraph {
                scope: None,
                flow_parameters: |_| BTreeMap::new(),
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        }));
        let host = Box::leak(Box::new(NodeRegistration {
            kind: "test.host-flow",
            factory: crate::NodeFactory::Subgraph {
                scope: Some(crate::SubgraphScope::Host),
                flow_parameters: |_| BTreeMap::new(),
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        }));
        let loop_scope = Box::leak(Box::new(NodeRegistration {
            kind: "test.loop-flow",
            factory: crate::NodeFactory::Subgraph {
                scope: Some(crate::SubgraphScope::Loop),
                flow_parameters: |_| BTreeMap::new(),
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        }));
        let iteration = Box::leak(Box::new(NodeRegistration {
            kind: "test.iteration-flow",
            factory: crate::NodeFactory::Subgraph {
                scope: Some(crate::SubgraphScope::Iteration),
                flow_parameters: |_| BTreeMap::new(),
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        }));
        let registry =
            NodeRegistry::from_registrations([&FIRST, value, host, loop_scope, iteration]).unwrap();
        assert_eq!(
            registry.subgraph_scopes(),
            BTreeMap::from([
                ("test.host-flow".into(), crate::SubgraphScope::Host),
                (
                    "test.iteration-flow".into(),
                    crate::SubgraphScope::Iteration
                ),
                ("test.loop-flow".into(), crate::SubgraphScope::Loop),
            ])
        );
        for (kind, expected) in [
            ("test.duplicate", None),
            ("test.value-flow", None),
            ("test.host-flow", Some(crate::SubgraphScope::Host)),
            ("test.loop-flow", Some(crate::SubgraphScope::Loop)),
            ("test.iteration-flow", Some(crate::SubgraphScope::Iteration)),
        ] {
            assert_eq!(registry.get(kind).unwrap().subgraph_scope(), expected);
        }
    }

    #[test]
    fn subgraph_factory_retains_plain_instantiation() {
        let registration = NodeRegistration {
            kind: "test.subgraph",
            factory: crate::NodeFactory::Subgraph {
                scope: None,
                flow_parameters: |config| {
                    config
                        .get("body")
                        .filter(|value| !value.is_null())
                        .map(|value| ("body".into(), value.clone()))
                        .into_iter()
                        .collect()
                },
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        };
        assert!(registration.accepts_subgraphs());
        assert!(registration.instantiate(Value::Null).is_ok());
    }

    #[test]
    fn bound_subgraphs_validate_static_names_without_config_flow_discovery() {
        static BOUND: NodeRegistration = NodeRegistration {
            kind: "test.bound",
            factory: crate::NodeFactory::BoundSubgraph {
                bindings: |_| std::collections::BTreeSet::from(["child".into()]),
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        };
        let registry = NodeRegistry::from_registrations([&BOUND]).unwrap();
        let config = serde_json::json!({"routes":["child"],"child":{"path":"must-not-read.json"}});
        assert!(BOUND.accepts_subgraphs());
        assert_eq!(BOUND.subgraph_scope(), None);
        assert!(BOUND.flow_parameters(&config).is_empty());
        assert!(registry.flow_extractors()["test.bound"](&config).is_empty());
        assert_eq!(
            BOUND.compiled_bindings(&config),
            std::collections::BTreeSet::from(["child".into()])
        );
        let body =
            || crate::PreparedSubgraph::new(Vec::new(), Vec::new(), |_| Ok(Default::default()));
        assert!(
            BOUND
                .instantiate_subgraphs("owner", config.clone(), BTreeMap::new())
                .is_err()
        );
        assert!(
            BOUND
                .instantiate_subgraphs(
                    "owner",
                    config.clone(),
                    BTreeMap::from([("other".into(), body())])
                )
                .is_err()
        );
        assert!(
            BOUND
                .instantiate_subgraphs(
                    "owner",
                    config.clone(),
                    BTreeMap::from([("child".into(), body())])
                )
                .is_ok()
        );
        assert!(BOUND.instantiate(config).is_ok());
    }

    #[test]
    fn flow_extractors_include_plain_kinds_and_preserve_receiver_selection() {
        static FLOW: NodeRegistration = NodeRegistration {
            kind: "test.flow",
            factory: crate::NodeFactory::Subgraph {
                scope: None,
                flow_parameters: |config| {
                    ["selected", "fallback"]
                        .into_iter()
                        .filter_map(|name| {
                            config
                                .get(name)
                                .filter(|value| !value.is_null())
                                .map(|value| (name.into(), value.clone()))
                        })
                        .collect()
                },
                plain: first_factory,
                prepared: |_, config, _| first_factory(config),
            },
        };
        let registry = NodeRegistry::from_registrations([&FIRST, &FLOW]).unwrap();
        let extractors = registry.flow_extractors();
        assert_eq!(extractors.len(), 2);
        assert!(!extractors.contains_key("unknown"));
        for config in [
            Value::Null,
            serde_json::json!({
                "selected": {"nodes": []}, "fallback": null,
                "option": {"nodes": []}, "unknown": {"nodes": []},
            }),
        ] {
            assert!(extractors["test.duplicate"](&config).is_empty());
            assert_eq!(
                extractors["test.flow"](&config),
                FLOW.flow_parameters(&config)
            );
        }
        assert_eq!(
            extractors["test.flow"](
                &serde_json::json!({"selected": 1, "fallback": 2, "option": 3})
            ),
            BTreeMap::from([
                ("selected".into(), Value::from(1)),
                ("fallback".into(), Value::from(2))
            ])
        );
    }

    #[test]
    fn rejects_duplicate_node_kinds() {
        let error = NodeRegistry::from_registrations([&FIRST, &SECOND]).unwrap_err();

        assert!(
            matches!(error, NodeRegistryError::DuplicateKind { ref kind } if kind == "test.duplicate")
        );
    }

    #[test]
    fn local_registration_is_isolated_and_keeps_the_original_on_duplicate() {
        let mut registry = NodeRegistry::from_inventory().unwrap();
        registry.register(&FIRST).unwrap();
        assert!(matches!(
            registry.register(&SECOND),
            Err(NodeRegistryError::DuplicateKind { kind }) if kind == FIRST.kind
        ));
        assert!(std::ptr::eq(registry.get(FIRST.kind).unwrap(), &FIRST));
        assert!(
            NodeRegistry::from_inventory()
                .unwrap()
                .get(FIRST.kind)
                .is_none()
        );
    }

    #[test]
    fn rejects_reserved_workflow_kinds() {
        static ROOT_SOURCE: NodeRegistration = NodeRegistration {
            kind: crate::ROOT_SOURCE_ID,
            factory: crate::NodeFactory::Plain(first_factory),
        };
        static PORTAL_SOURCE: NodeRegistration = NodeRegistration {
            kind: crate::PORTAL_SOURCE_ID,
            factory: crate::NodeFactory::Plain(first_factory),
        };
        static ASSIGN: NodeRegistration = NodeRegistration {
            kind: crate::ASSIGN_KIND,
            factory: crate::NodeFactory::Plain(first_factory),
        };
        for registration in [&RESERVED, &ROOT_SOURCE, &PORTAL_SOURCE, &ASSIGN] {
            assert!(matches!(
                NodeRegistry::from_registrations([registration]),
                Err(NodeRegistryError::ReservedKind { .. })
            ));
        }
    }

    #[derive(Debug)]
    struct TestDynamicProvider(&'static str);

    impl DynamicNodeProvider for TestDynamicProvider {
        fn kind(&self) -> &str {
            self.0
        }

        fn instantiate(&self, config: Value) -> Result<crate::PreparedNode, crate::NodeBuildError> {
            first_factory(config)
        }
    }

    #[test]
    fn dynamic_providers_resolve_validate_and_enforce_uniqueness() {
        let mut registry = NodeRegistry::default();
        assert!(matches!(
            registry.register_dynamic(Arc::new(TestDynamicProvider(crate::ROOT_SOURCE_ID))),
            Err(NodeRegistryError::ReservedKind { .. })
        ));

        registry
            .register_dynamic(Arc::new(TestDynamicProvider("test.dynamic")))
            .unwrap();
        assert!(matches!(
            registry.register_dynamic(Arc::new(TestDynamicProvider("test.dynamic"))),
            Err(NodeRegistryError::DuplicateKind { ref kind }) if kind == "test.dynamic"
        ));

        // Collision between static and dynamic registrations in both orders.
        static DYNAMIC_COLLISION: NodeRegistration = NodeRegistration {
            kind: "test.dynamic",
            factory: crate::NodeFactory::Plain(first_factory),
        };
        assert!(matches!(
            registry.register(&DYNAMIC_COLLISION),
            Err(NodeRegistryError::DuplicateKind { ref kind }) if kind == "test.dynamic"
        ));
        registry.register(&FIRST).unwrap();
        assert!(matches!(
            registry.register_dynamic(Arc::new(TestDynamicProvider(FIRST.kind))),
            Err(NodeRegistryError::DuplicateKind { ref kind }) if kind == FIRST.kind
        ));

        let resolved = registry.resolve("test.dynamic").unwrap();
        assert_eq!(resolved.kind(), "test.dynamic");
        assert!(!resolved.accepts_subgraphs());
        assert_eq!(resolved.subgraph_scope(), None);
        assert!(resolved.flow_parameters(&Value::Null).is_empty());
        assert!(resolved.compiled_bindings(&Value::Null).is_empty());
        let node_def = crate::NodeDefinition {
            id: "n".into(),
            kind: "test.dynamic".into(),
            config: Value::Null,
        };
        assert!(
            resolved
                .validate_flow_parameters(&node_def, crate::WorkflowDefinitionVersion::V2026_11_28)
                .unwrap()
                .is_empty()
        );
        assert!(resolved.instantiate(Value::Null).is_ok());
        assert!(
            resolved
                .instantiate_subgraphs("n", Value::Null, BTreeMap::new())
                .is_err()
        );

        let owned = resolved.to_owned();
        assert_eq!(owned.as_ref().kind(), "test.dynamic");

        let static_resolved = registry.resolve(FIRST.kind).unwrap();
        assert_eq!(static_resolved.kind(), FIRST.kind);
        assert_eq!(static_resolved.subgraph_scope(), None);
        assert!(static_resolved.flow_parameters(&Value::Null).is_empty());
    }
}
