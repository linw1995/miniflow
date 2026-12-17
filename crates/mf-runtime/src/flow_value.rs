use crate::{
    ExecutionContext, Flow, FlowOutputs, NodeBuildError, NodeIdentity, NodePorts, PortSpec,
    PreparedSubgraph, WorkflowArguments, WorkflowRunError,
};
use serde_json::Value;
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

/// An immutable, process-local handle to a Flow.
///
/// Clones share preparation and explicitly configured values, never invocation state
/// or the producer's context. Handles have identity equality and no serialization.
#[derive(Clone)]
pub struct FlowValue(
    Arc<PreparedSubgraph>,
    InvocationBoundary,
    Arc<WorkflowArguments>,
    Arc<BTreeMap<String, crate::ValueRef>>,
);

/// Prepared portal templates resolved when publishing a Flow value or invoking a call.
/// Only their resulting values survive; the producer's context is never retained.
pub struct PortalConfiguration {
    templates: BTreeMap<String, crate::ConfigTemplate>,
}

#[derive(Debug, Snafu)]
pub enum PortalConfigurationError {
    #[snafu(display("portal name `{portal}` must be nonblank"))]
    PortalName { portal: String },
    #[snafu(display("portal `{portal}` configuration: {source}"))]
    PortalTemplate {
        portal: String,
        source: crate::ConfigTemplateError,
    },
}

impl From<PortalConfigurationError> for NodeBuildError {
    fn from(source: PortalConfigurationError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}

impl From<PortalConfigurationError> for crate::NodeExecutionError {
    fn from(source: PortalConfigurationError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}

impl PortalConfiguration {
    pub fn new(portals: BTreeMap<String, Value>) -> Result<Self, PortalConfigurationError> {
        let mut templates = BTreeMap::new();
        for (name, value) in portals {
            ensure!(!name.trim().is_empty(), PortalNameSnafu { portal: &name });
            let template = crate::ConfigTemplate::parse(value)
                .context(PortalTemplateSnafu { portal: &name })?;
            templates.insert(name, template);
        }
        Ok(Self { templates })
    }

    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    pub fn references(&self) -> Vec<crate::ContextReference> {
        self.templates
            .iter()
            .flat_map(|(portal, template)| template.references(&format!("portals.{portal}")))
            .collect()
    }

    pub fn resolve(
        &self,
        context: &ExecutionContext,
    ) -> Result<BTreeMap<String, crate::ValueRef>, PortalConfigurationError> {
        self.templates
            .iter()
            .map(|(portal, template)| {
                let value = template
                    .resolve(context)
                    .context(PortalTemplateSnafu { portal })?;
                Ok((portal.clone(), value))
            })
            .collect()
    }
}

impl fmt::Debug for PortalConfiguration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PortalConfiguration")
            .finish_non_exhaustive()
    }
}

/// Prepared startup templates resolved only when a producer publishes its Flow.
/// Only their resulting values survive; the producer's context is never retained.
pub struct FlowInputConfiguration {
    flow: FlowValue,
    templates: BTreeMap<String, crate::ConfigTemplate>,
}

#[derive(Debug, Snafu)]
pub enum FlowInputConfigurationError {
    #[snafu(transparent)]
    Input { source: crate::WorkflowInputError },
    #[snafu(display("Flow input `{input}` configuration: {source}"))]
    Template {
        input: String,
        source: crate::ConfigTemplateError,
    },
}

impl From<FlowInputConfigurationError> for NodeBuildError {
    fn from(source: FlowInputConfigurationError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}
impl From<FlowInputConfigurationError> for crate::NodeExecutionError {
    fn from(source: FlowInputConfigurationError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}

impl FlowInputConfiguration {
    pub fn references(&self) -> Vec<crate::ContextReference> {
        self.templates
            .iter()
            .flat_map(|(input, template)| template.references(&format!("inputs.{input}")))
            .collect()
    }

    pub fn properties(&self) -> Value {
        self.flow.properties_for(self.templates.keys())
    }

    pub fn resolve(
        &self,
        context: &ExecutionContext,
    ) -> Result<FlowValue, FlowInputConfigurationError> {
        let arguments = self
            .templates
            .iter()
            .map(|(input, template)| {
                let value = template.resolve(context).context(TemplateSnafu { input })?;
                Ok((input.clone(), value))
            })
            .collect::<Result<_, FlowInputConfigurationError>>()?;
        Ok(self.flow.bind_inputs(WorkflowArguments(arguments))?)
    }
}

impl fmt::Debug for FlowInputConfiguration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FlowInputConfiguration")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
enum InvocationBoundary {
    Local,
    External,
}

#[derive(Debug, Snafu)]
pub enum FlowValueBuildError {
    #[snafu(display("Flow value {direction} port `{name}` must be nonblank and unique"))]
    InvalidPort {
        direction: &'static str,
        name: String,
    },
    #[snafu(display("Flow value port `{name}`: {source}"))]
    TypeDepth {
        name: String,
        source: crate::TypeDepthError,
    },
    #[snafu(display("Flow value input binding: {source}"))]
    InputBinding { source: crate::WorkflowInputError },
    #[snafu(display("external Flow manifest: {source}"))]
    Manifest {
        source: crate::WorkflowManifestError,
    },
    #[snafu(display("external Flow outputs must match the manifest's names and optionality"))]
    ManifestOutputs,
}

impl From<FlowValueBuildError> for NodeBuildError {
    fn from(source: FlowValueBuildError) -> Self {
        Box::<dyn std::error::Error + Send + Sync>::from(source).into()
    }
}

impl FlowValue {
    /// Checks the interface without running the body or resolving execution resources.
    pub fn new(body: PreparedSubgraph) -> Result<Self, NodeBuildError> {
        let mut names = BTreeSet::new();
        for (node, ports) in &body.inputs.inputs {
            for (port, input) in ports {
                let name = crate::output_id(node, port);
                ensure!(
                    !node.trim().is_empty()
                        && !port.trim().is_empty()
                        && names.insert(name.clone()),
                    InvalidPortSnafu {
                        direction: "input",
                        name: &name,
                    }
                );
                input
                    .value_type
                    .check_depth()
                    .context(TypeDepthSnafu { name: &name })?;
                input
                    .binding
                    .validate(&name, &input.value_type)
                    .context(InputBindingSnafu)?;
            }
        }
        names.clear();
        for port in body.outputs.iter().chain(&body.stream_outputs) {
            ensure!(
                !port.name.trim().is_empty() && names.insert(port.name.to_string()),
                InvalidPortSnafu {
                    direction: "output",
                    name: port.name.as_ref(),
                }
            );
            port.value_type.check_depth().context(TypeDepthSnafu {
                name: port.name.as_ref(),
            })?;
        }
        Ok(Self(
            Arc::new(body),
            InvocationBoundary::Local,
            Arc::default(),
            Arc::default(),
        ))
    }

    /// Wraps a manifest-backed executor observed independently, such as a
    /// runner process. Its interface comes from the validated manifest; internal
    /// nodes and definition identity remain with the independent executor, not
    /// the caller-side prepared body. Output types supplement historical manifests,
    /// which record only output names and optionality. The prepared executor owns
    /// per-invocation input binding and its process lifecycle. Record-mode
    /// runners expose every selection as a stream port, with no terminal outputs.
    /// Records may originate in different execution domains, so those ports are
    /// optional per emission even when a selection is required in its own domain.
    pub fn external(
        manifest: &crate::WorkflowManifest,
        outputs: Vec<PortSpec>,
        execute: impl Fn(
            &mut ExecutionContext,
            &mut dyn crate::EmissionSink,
        ) -> Result<FlowOutputs, WorkflowRunError>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, NodeBuildError> {
        manifest.validate().context(ManifestSnafu)?;
        ensure!(
            outputs.len() == manifest.definition.outputs.len()
                && outputs.iter().all(|port| manifest
                    .definition
                    .outputs
                    .iter()
                    .any(|output| output.name == port.name && output.optional != port.required)),
            ManifestOutputsSnafu
        );
        let (outputs, stream_outputs) = if manifest.descriptor.description.is_streaming() {
            (
                Vec::new(),
                outputs
                    .into_iter()
                    .map(|mut port| {
                        port.required = false;
                        port
                    })
                    .collect(),
            )
        } else {
            (outputs, Vec::new())
        };
        let body = PreparedSubgraph::streaming(Vec::new(), outputs, stream_outputs, execute)
            .with_input_schema(manifest.descriptor.input_schema.clone());
        let mut value = Self::new(body)?;
        value.1 = InvocationBoundary::External;
        Ok(value)
    }

    /// Wraps an already prepared native Flow without capturing any caller state.
    ///
    /// `Flow` retains node IDs but not registry kind names or a definition origin.
    /// These identities are therefore explicitly native; observation requires an
    /// origin supplied through [`PreparedSubgraph::with_origin`] instead.
    pub fn from_flow(flow: Flow) -> Result<Self, NodeBuildError> {
        let nodes = flow
            .nodes()
            .iter()
            .map(|node| NodeIdentity {
                id: node.definition_id.to_string(),
                kind: "native.task".into(),
                path: Vec::new(),
            })
            .collect();
        Self::new(PreparedSubgraph::from_flow(flow, nodes))
    }

    pub fn body(&self) -> &PreparedSubgraph {
        &self.0
    }

    /// Interface properties owned by this callable body.
    ///
    /// A caller can consume them as ordinary JSON without receiving the native
    /// Flow. Derivation reads only the prepared interface; it never executes the
    /// body or serializes its nodes.
    pub fn properties(&self) -> Value {
        self.properties_for(std::iter::empty())
    }

    fn properties_for<'a>(&'a self, names: impl Iterator<Item = &'a String>) -> Value {
        let configured: BTreeSet<_> = self.2.0.keys().chain(names).collect();
        let mut properties = self.0.properties();
        if let Some(startup) = properties["startup"].as_str().map(str::to_owned) {
            let mut hidden = BTreeSet::new();
            for parameter in properties["parameters"].as_array_mut().unwrap() {
                let name = parameter["name"].as_str().unwrap().to_owned();
                if configured.contains(&crate::output_id(&startup, &name)) {
                    parameter["configured"] = true.into();
                    hidden.insert(name);
                }
            }
            properties["allowed"]
                .as_object_mut()
                .unwrap()
                .retain(|name, _| !hidden.contains(name));
            properties["required"]
                .as_array_mut()
                .unwrap()
                .retain(|name| !hidden.contains(name.as_str().unwrap()));
            if let Some(input_schema) = properties["input_schema"].as_object_mut() {
                if let Some(props) = input_schema
                    .get_mut("properties")
                    .and_then(Value::as_object_mut)
                {
                    props.retain(|name, _| !hidden.contains(name));
                }
                if let Some(req) = input_schema
                    .get_mut("required")
                    .and_then(Value::as_array_mut)
                {
                    req.retain(|name| !hidden.contains(name.as_str().unwrap()));
                }
            }
        }
        properties
    }

    /// Prepares the same context templates used by execution-time node configuration.
    /// Input names and literal types are checked without resolving context or sources.
    pub fn configure_inputs(
        &self,
        inputs: BTreeMap<String, Value>,
    ) -> Result<FlowInputConfiguration, FlowInputConfigurationError> {
        let mut templates = BTreeMap::new();
        for (name, value) in inputs {
            let name = self.0.inputs.qualify_name(&name)?;
            let input =
                self.0
                    .inputs
                    .parameter(&name)
                    .context(crate::workflow_inputs::InvalidSnafu {
                        path: crate::workflow_inputs::pointer("", &name),
                        message: "unknown workflow input",
                    })?;
            ensure!(
                !self.2.0.contains_key(&name) && !templates.contains_key(&name),
                crate::workflow_inputs::InvalidSnafu {
                    path: crate::workflow_inputs::pointer("", &name),
                    message: "workflow input is already configured",
                }
            );
            let template =
                crate::ConfigTemplate::parse(value).context(TemplateSnafu { input: &name })?;
            if let Some(value) = template.literal() {
                input.value_type.validate_shared(value).context(
                    crate::workflow_inputs::TypeMismatchSnafu {
                        path: crate::workflow_inputs::pointer("", &name),
                    },
                )?;
            }
            templates.insert(name, template);
        }
        Ok(FlowInputConfiguration {
            flow: self.clone(),
            templates,
        })
    }

    /// Immutably binds a subset of startup inputs, preserving native values and markers.
    pub fn bind_inputs(
        &self,
        mut arguments: WorkflowArguments,
    ) -> Result<Self, crate::WorkflowInputError> {
        let count = arguments.0.len();
        arguments.qualify_inputs(&self.0.inputs)?;
        ensure!(
            count == arguments.0.len(),
            crate::workflow_inputs::InvalidSnafu {
                path: "",
                message: "workflow input has duplicate aliases",
            }
        );
        self.0.inputs.validate_values(&arguments)?;
        self.reject_configured_inputs(&arguments)?;
        if arguments.0.is_empty() {
            return Ok(self.clone());
        }
        self.0.inputs.mark_secrets(&mut arguments);
        let mut bound = self.2.as_ref().clone();
        bound.0.extend(arguments.0);
        Ok(Self(
            self.0.clone(),
            self.1,
            Arc::new(bound),
            self.3.clone(),
        ))
    }

    pub fn portals(&self) -> &BTreeMap<String, crate::ValueRef> {
        &self.3
    }

    /// Immutably overlays call-scoped portal values onto this callable handle,
    /// preserving native values and secret markers without retaining producer context.
    pub fn bind_portals(
        &self,
        portals: BTreeMap<String, crate::ValueRef>,
    ) -> Result<Self, PortalConfigurationError> {
        for name in portals.keys() {
            ensure!(!name.trim().is_empty(), PortalNameSnafu { portal: name });
        }
        if portals.is_empty() {
            return Ok(self.clone());
        }
        let mut bound = self.3.as_ref().clone();
        bound.extend(portals);
        Ok(Self(
            self.0.clone(),
            self.1,
            self.2.clone(),
            Arc::new(bound),
        ))
    }

    /// Combines caller arguments with configured inputs without allowing overrides.
    /// Static dispatch uses this before invoking its frozen copy of the same body.
    pub fn invocation_arguments(
        &self,
        mut arguments: WorkflowArguments,
    ) -> Result<WorkflowArguments, crate::WorkflowInputError> {
        arguments.qualify_inputs(&self.0.inputs)?;
        self.reject_configured_inputs(&arguments)?;
        let mut merged = self.2.as_ref().clone();
        merged.0.extend(arguments.0);
        self.0.inputs.mark_secrets(&mut merged);
        Ok(merged)
    }

    fn reject_configured_inputs(
        &self,
        arguments: &WorkflowArguments,
    ) -> Result<(), crate::WorkflowInputError> {
        for name in arguments.0.keys() {
            ensure!(
                !self.2.0.contains_key(name),
                crate::workflow_inputs::InvalidSnafu {
                    path: crate::workflow_inputs::pointer("", name),
                    message: "configured workflow input cannot be overridden",
                }
            );
        }
        Ok(())
    }

    /// Uses Call's qualified `node.port` names and effective requiredness.
    pub fn input_ports(&self) -> Vec<PortSpec> {
        let mut ports: Vec<_> = self
            .0
            .inputs
            .inputs
            .iter()
            .flat_map(|(node, ports)| {
                ports.iter().map(move |(name, input)| {
                    PortSpec::owned(
                        crate::output_id(node, name),
                        input.value_type.clone(),
                        input.required
                            && input.binding.env.is_none()
                            && input.binding.default.is_none(),
                    )
                })
            })
            .collect();
        ports.retain(|port| !self.2.0.contains_key(port.name.as_ref()));
        ports.sort_by(|left, right| left.name.cmp(&right.name));
        ports
    }

    pub fn output_ports(&self) -> &[PortSpec] {
        &self.0.outputs
    }

    pub fn stream_output_ports(&self) -> &[PortSpec] {
        &self.0.stream_outputs
    }

    /// Returns canonical ordinary ports. Incremental ports are exposed separately
    /// by [`Self::stream_output_ports`]. Declaration order is not part of the contract.
    pub fn signature(&self) -> NodePorts {
        let mut outputs = self.output_ports().to_vec();
        outputs.sort_by(|left, right| left.name.cmp(&right.name));
        NodePorts {
            inputs: self.input_ports(),
            outputs,
        }
    }

    /// Executes with fresh arguments, values, and loop control, sharing only the
    /// invoking context's execution services, limits, and cancellation.
    /// Emissions are drained and discarded; use [`Self::invoke_with_sink`] to consume them.
    pub fn invoke(
        &self,
        id: &str,
        arguments: WorkflowArguments,
        context: &mut ExecutionContext,
    ) -> Result<FlowOutputs, WorkflowRunError> {
        self.invoke_with_sink(id, arguments, context, &mut crate::DiscardSink)
    }

    /// Forwards emissions with backpressure and returns only terminal outputs.
    /// Event bodies finish through the existing owned invocation lifecycle. As
    /// with static Call, a delivery failure cancels the enclosing execution.
    pub fn invoke_with_sink(
        &self,
        id: &str,
        arguments: WorkflowArguments,
        context: &mut ExecutionContext,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<FlowOutputs, WorkflowRunError> {
        ensure!(
            self.0
                .relations
                .as_ref()
                .is_none_or(|relations| relations.is_callable()),
            crate::runner::ContextSnafu {
                definition_id: id,
                message: "Flow invocation requires an independent body; an implicit scope frame is unavailable",
            }
        );
        let arguments = self.invocation_arguments(arguments)?;
        if matches!(self.1, InvocationBoundary::External) {
            return context.run_external_flow_with_portals(
                id,
                arguments,
                self.portals(),
                |child| {
                    let mut emitter = crate::Emitter::new(
                        id,
                        self.stream_output_ports(),
                        child.cancellation(),
                        sink,
                    );
                    let mut stream = crate::SubgraphStream::new(id, child, &mut emitter);
                    let outputs = self.0.execute_with_sink(child, &mut stream)?;
                    self.validate_outputs(id, &outputs)?;
                    Ok(outputs)
                },
            );
        }
        let origin = self.0.origin();
        context.run_flow_with_portals(
            id,
            arguments,
            self.portals(),
            origin.as_ref(),
            &self.0.nodes,
            |child| {
                let mut stream = crate::SubgraphStream::new(id, child, sink);
                self.0.invoke_with_sink(child, &mut stream)
            },
        )
    }

    fn validate_outputs(&self, id: &str, outputs: &FlowOutputs) -> Result<(), WorkflowRunError> {
        for name in outputs.keys() {
            ensure!(
                self.0.outputs.iter().any(|port| port.name == name.as_str()),
                crate::runner::InvalidOutputSnafu {
                    definition_id: id,
                    message: format!("Flow returned undeclared output `{name}`"),
                }
            );
        }
        for port in &self.0.outputs {
            if let Some(value) = outputs.get(port.name.as_ref()) {
                port.value_type
                    .validate_shared(value)
                    .context(crate::runner::OutputTypeSnafu {
                        definition_id: id,
                        output: port.name.as_ref(),
                    })?;
            } else {
                ensure!(
                    !port.required,
                    crate::runner::InvalidOutputSnafu {
                        definition_id: id,
                        message: format!("Flow did not return required output `{}`", port.name),
                    }
                );
            }
        }
        Ok(())
    }
}

impl fmt::Debug for FlowValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("FlowValue").finish_non_exhaustive()
    }
}

impl PartialEq for FlowValue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            && Arc::ptr_eq(&self.2, &other.2)
            && Arc::ptr_eq(&self.3, &other.3)
    }
}

impl Eq for FlowValue {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputBinding, ValueRef, ValueType, WorkflowInput, WorkflowInputSchema};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn body() -> PreparedSubgraph {
        PreparedSubgraph::new(Vec::new(), Vec::new(), |_| {
            panic!("inspecting a Flow handle must not execute its body")
        })
    }

    fn business_error(error: &NodeBuildError) -> &FlowValueBuildError {
        let NodeBuildError::FactoryFailed { source } = error else {
            panic!("expected shared Flow contract error, got {error}");
        };
        source.downcast_ref().unwrap()
    }

    fn configurable() -> FlowValue {
        let schema = serde_json::from_value(json!({"inputs":{"params":{
            "token":{"type":"string","required":true,"binding":{"secret":true}},
            "scope":{"type":"string","required":true},
            "query":{"type":"string","required":true},
            "count":{"type":"uint","required":false,"binding":{"default":5}},
            "callback":{"type":"flow","required":false}
        }},"stdin":{}}))
        .unwrap();
        FlowValue::new(
            PreparedSubgraph::new(
                vec![],
                vec![PortSpec::new("arguments", ValueType::Object, true)],
                |context| {
                    Ok(crate::FlowOutputs::from([(
                        "arguments".into(),
                        ValueRef::object(
                            context
                                .workflow_arguments()
                                .0
                                .iter()
                                .map(|(name, value)| (name.as_str().into(), value.clone())),
                        ),
                    )]))
                },
            )
            .with_input_schema(schema),
        )
        .unwrap()
    }

    fn producer_context(token: ValueRef) -> ExecutionContext {
        let source = crate::FlowNode {
            definition_id: "source".into(),
            node: (),
            metadata: NodePorts {
                inputs: vec![],
                outputs: vec![PortSpec::new("token", ValueType::String, true)],
            }
            .into(),
            output_keys: Default::default(),
        };
        ExecutionContext::for_message(
            &source,
            crate::Outputs::from([("token".into(), token)]).into(),
        )
        .unwrap()
    }

    #[test]
    fn configured_inputs_use_producer_templates_without_capturing_context() {
        let flow = configurable();
        let configuration = flow
            .configure_inputs(BTreeMap::from([
                (
                    "token".into(),
                    json!({"$template":"Bearer {{ source.token }}"}),
                ),
                ("params.scope".into(), json!("fixed-scope")),
            ]))
            .unwrap();
        assert_eq!(
            configuration.references(),
            vec![crate::ContextReference::new(
                "source.token",
                "inputs.params.token"
            )]
        );
        let properties = configuration.properties();
        assert!(properties["allowed"].get("token").is_none());
        assert!(properties["allowed"].get("scope").is_none());
        assert!(properties["allowed"].get("query").is_some());
        assert!(properties["allowed"].get("count").is_some());
        assert_eq!(properties["required"], json!(["query"]));
        let secret = ValueRef::from("synthetic-first-key").into_secret();
        let context = producer_context(secret);
        let configured = configuration.resolve(&context).unwrap();
        drop(context);
        assert_eq!(configured.properties(), properties);
        assert_eq!(
            configured
                .input_ports()
                .iter()
                .map(|port| port.name.as_ref())
                .collect::<Vec<_>>(),
            vec!["params.callback", "params.count", "params.query"]
        );
        let outputs = configured
            .invoke(
                "invoke",
                WorkflowArguments(crate::Inputs::from([("query".into(), "search".into())])),
                &mut ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(outputs["arguments"]["params.scope"], json!("fixed-scope"));
        assert_eq!(
            outputs["arguments"]["params.token"].as_str(),
            Some("Bearer synthetic-first-key")
        );
        assert!(outputs["arguments"]["params.token"].is_secret());
        assert!(!outputs["arguments"]["params.query"].contains_secret());
        assert!(!properties.to_string().contains("synthetic-first-key"));
        assert_eq!(
            format!("{configuration:?}"),
            "FlowInputConfiguration { .. }"
        );
        let other = configuration
            .resolve(&producer_context("synthetic-second-key".into()))
            .unwrap();
        assert_ne!(configured, other);
        assert_eq!(
            other.invocation_arguments(Default::default()).unwrap().0["params.token"].as_str(),
            Some("Bearer synthetic-second-key")
        );
        assert!(
            other.invocation_arguments(Default::default()).unwrap().0["params.token"].is_secret()
        );
    }

    #[test]
    fn native_partial_bindings_preserve_values_and_reject_every_override_alias() {
        let flow = configurable();
        let callback: ValueRef = FlowValue::new(body()).unwrap().into();
        let bound = flow
            .bind_inputs(WorkflowArguments(crate::Inputs::from([
                ("scope".into(), "fixed".into()),
                ("callback".into(), callback.clone()),
            ])))
            .unwrap();
        assert_ne!(flow, bound);
        assert_eq!(bound, bound.bind_inputs(Default::default()).unwrap());
        let arguments = bound.invocation_arguments(Default::default()).unwrap();
        assert!(arguments.0["params.callback"].ptr_eq(&callback));
        for name in ["scope", "params.scope"] {
            let override_args =
                WorkflowArguments(crate::Inputs::from([(name.into(), "override".into())]));
            assert!(bound.invocation_arguments(override_args.clone()).is_err());
            assert!(bound.bind_inputs(override_args).is_err());
            assert!(
                bound
                    .configure_inputs(BTreeMap::from([(name.into(), json!("override"))]))
                    .is_err()
            );
        }
        for arguments in [
            crate::Inputs::from([("unknown".into(), 1.into())]),
            crate::Inputs::from([("count".into(), "not-a-number".into())]),
            crate::Inputs::from([
                ("scope".into(), "one".into()),
                ("params.scope".into(), "two".into()),
            ]),
        ] {
            assert!(flow.bind_inputs(WorkflowArguments(arguments)).is_err());
        }
        assert!(flow.properties()["allowed"].get("scope").is_some());
        assert!(bound.properties()["allowed"].get("scope").is_none());
        assert!(bound.properties()["parameters"].as_array().unwrap().iter().any(|parameter| parameter["name"]=="callback" && parameter["configured"]==true));
    }

    #[test]
    fn invalid_flow_configuration_fails_before_invocation_and_retains_typed_sources() {
        let flow = configurable();
        for fields in [
            json!({"unknown":true}),
            json!({"scope":42}),
            json!({"scope":{"$ref":""}}),
            json!({"scope":"one","params.scope":"two"}),
        ] {
            let error = flow
                .configure_inputs(serde_json::from_value(fields).unwrap())
                .unwrap_err();
            let _: NodeBuildError = error.into();
        }
        for template in [
            json!({"$ref":"missing.output"}),
            json!({"$ref":"source.token","path":"/missing"}),
        ] {
            let configuration = flow
                .configure_inputs(BTreeMap::from([("scope".into(), template)]))
                .unwrap();
            let error = configuration
                .resolve(&producer_context("synthetic-key".into()))
                .unwrap_err();
            assert!(matches!(
                &error,
                FlowInputConfigurationError::Template { .. }
            ));
            assert!(!format!("{error:?}").contains("synthetic-key"));
            let _: crate::NodeExecutionError = error.into();
        }
        let wrong_type = flow
            .configure_inputs(BTreeMap::from([(
                "count".into(),
                json!({"$ref":"source.token"}),
            )]))
            .unwrap();
        assert!(matches!(
            wrong_type.resolve(&producer_context("string".into())),
            Err(FlowInputConfigurationError::Input { .. })
        ));
        let ambiguous = FlowValue::new(body().with_input_schema(serde_json::from_value(json!({"inputs":{
            "a":{"text":{"type":"string","required":false}},"b":{"text":{"type":"string","required":false}}
        },"stdin":{}})).unwrap())).unwrap();
        assert!(
            ambiguous
                .configure_inputs(BTreeMap::from([("text".into(), json!("value"))]))
                .is_err()
        );
        let configured = ambiguous
            .bind_inputs(WorkflowArguments(crate::Inputs::from([(
                "a.text".into(),
                "value".into(),
            )])))
            .unwrap();
        assert_eq!(configured.properties()["callable"], false);
    }

    #[test]
    fn identity_equality_and_safe_debug_do_not_inspect_preparation() {
        let prepared = body();
        let flow = FlowValue::new(prepared.clone()).unwrap();
        assert_eq!(flow, flow.clone());
        assert_ne!(flow, FlowValue::new(prepared).unwrap());
        assert_eq!(format!("{flow:?}"), "FlowValue { .. }");
        assert!(flow.input_ports().is_empty());
        assert!(flow.output_ports().is_empty());
    }

    fn external_manifest() -> crate::WorkflowManifest {
        crate::WorkflowManifest::from_graph(
            &(crate::CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version":"2026-10-28", "dependencies":{},
                    "nodes":[{"id":"params", "kind":"builtin.parameters", "config":{
                        "parameters":{"text":{"type":"string"}}
                    }}],
                    "outputs":[{"name":"answer", "node":"params", "port":"text"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into()],
                relations: Default::default(),
                children: Default::default(),
            }),
            serde_json::from_value(json!({
                "inputs":{"params":{"text":{"type":"string", "required":true}}},
                "stdin":{}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn external_capabilities_derive_and_validate_the_manifest_contract() {
        let mut manifest = external_manifest();
        let outputs = vec![PortSpec::new("answer", ValueType::String, true)];
        let flow = FlowValue::external(&manifest, outputs.clone(), |_, _| {
            panic!("preparation must not execute")
        })
        .unwrap();
        assert_eq!(flow.body().inputs, manifest.descriptor.input_schema);
        assert!(flow.body().nodes.is_empty());
        assert!(flow.body().origin().is_none());
        assert!(matches!(
            business_error(
                &FlowValue::external(&manifest, vec![], |_, _| unreachable!()).unwrap_err()
            ),
            FlowValueBuildError::ManifestOutputs
        ));
        manifest.descriptor.description.execution =
            Some(mf_telemetry::description::ExecutionDescription {
                mode: mf_telemetry::description::ExecutionMode::Stream,
            });
        let streaming =
            FlowValue::external(&manifest, outputs.clone(), |_, _| unreachable!()).unwrap();
        assert!(streaming.output_ports().is_empty());
        assert_eq!(
            streaming.stream_output_ports(),
            [PortSpec::new("answer", ValueType::String, false)]
        );
        assert!(streaming.body().relations.is_none());
        manifest.descriptor.description.execution_order.clear();
        assert!(matches!(
            business_error(
                &FlowValue::external(&manifest, outputs, |_, _| unreachable!()).unwrap_err()
            ),
            FlowValueBuildError::Manifest { .. }
        ));
    }

    #[test]
    fn execution_resources_do_not_restrict_capability_construction() {
        let event = PreparedSubgraph::from_stream_factory(
            Vec::new(),
            WorkflowInputSchema::default(),
            Vec::new(),
            || panic!("constructing Event values must not instantiate a stream"),
        );
        assert!(FlowValue::new(event).unwrap().body().is_event_stream());
        let scoped = body().with_relations(crate::GraphRelations {
            scope: Some(crate::ScopeRelations {
                input: "%frame".into(),
                values: BTreeMap::new(),
                state_outputs: BTreeMap::new(),
                writes: BTreeMap::new(),
                exits: Default::default(),
            }),
            ..Default::default()
        });
        let scoped = FlowValue::new(scoped).unwrap();
        assert!(matches!(
            scoped.invoke("call", Default::default(), &mut Default::default()),
            Err(WorkflowRunError::Context { .. })
        ));
        for requirement in [
            crate::StdinRequirement::Always,
            crate::StdinRequirement::UnlessInput("value".into()),
        ] {
            let stdin = body().with_input_schema(WorkflowInputSchema {
                stdin: BTreeMap::from([("reader".into(), requirement)]),
                ..Default::default()
            });
            let stdin = FlowValue::new(stdin).unwrap();
            assert!(matches!(
                stdin.invoke("call", Default::default(), &mut Default::default()),
                Err(WorkflowRunError::WorkflowInputs { .. })
            ));
        }
        let streaming = PreparedSubgraph::streaming(
            Vec::new(),
            Vec::new(),
            vec![PortSpec::new("stream", ValueType::Any, true)],
            |_, _| panic!("constructing streaming values must not execute them"),
        );
        assert_eq!(
            FlowValue::new(streaming)
                .unwrap()
                .stream_output_ports()
                .len(),
            1
        );
        FlowValue::new(body().with_relations(crate::GraphRelations::default())).unwrap();
    }

    #[test]
    fn actual_signature_flattens_inputs_and_applies_call_requiredness() {
        let inputs = serde_json::from_value(json!({
            "inputs": {
                "z": {"b": {"type":"string", "required":true}},
                "a": {
                    "optional": {"type":"int", "required":false},
                    "default": {"type":"int", "required":true, "binding":{"default":1}},
                    "environment": {"type":"string", "required":true, "binding":{"env":"NOT_READ_DURING_FLOW_PREPARATION"}}
                }
            },
            "stdin": {}
        }))
        .unwrap();
        let mut prepared = body().with_input_schema(inputs);
        prepared.outputs = vec![
            PortSpec::new("z", ValueType::Any, false),
            PortSpec::new("a", ValueType::String, true),
        ];
        let flow = FlowValue::new(prepared).unwrap();
        assert_eq!(
            flow.input_ports(),
            [
                PortSpec::new("a.default", ValueType::Int64, false),
                PortSpec::new("a.environment", ValueType::String, false),
                PortSpec::new("a.optional", ValueType::Int64, false),
                PortSpec::new("z.b", ValueType::String, true),
            ]
        );
        assert_eq!(
            flow.signature().outputs,
            [
                PortSpec::new("a", ValueType::String, true),
                PortSpec::new("z", ValueType::Any, false),
            ]
        );
    }

    #[test]
    fn ambiguous_blank_or_deep_ports_and_bad_bindings_are_rejected() {
        let input = WorkflowInput {
            value_type: ValueType::Any,
            required: true,
            binding: InputBinding::default(),
        };
        let ambiguous = WorkflowInputSchema {
            inputs: BTreeMap::from([
                ("a.b".into(), BTreeMap::from([("c".into(), input.clone())])),
                ("a".into(), BTreeMap::from([("b.c".into(), input.clone())])),
            ]),
            stdin: BTreeMap::new(),
        };
        for inputs in [
            ambiguous,
            WorkflowInputSchema {
                inputs: BTreeMap::from([(
                    " ".into(),
                    BTreeMap::from([("x".into(), input.clone())]),
                )]),
                ..Default::default()
            },
            WorkflowInputSchema {
                inputs: BTreeMap::from([(
                    "x".into(),
                    BTreeMap::from([(" ".into(), input.clone())]),
                )]),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                business_error(&FlowValue::new(body().with_input_schema(inputs)).unwrap_err()),
                FlowValueBuildError::InvalidPort {
                    direction: "input",
                    ..
                }
            ));
        }
        // A flat name shared by two startup nodes cannot select one argument.
        let shared = WorkflowInputSchema {
            inputs: BTreeMap::from([
                (
                    "first".into(),
                    BTreeMap::from([("value".into(), input.clone())]),
                ),
                (
                    "second".into(),
                    BTreeMap::from([("value".into(), input.clone())]),
                ),
            ]),
            stdin: BTreeMap::new(),
        };
        let flow = FlowValue::new(body().with_input_schema(shared.clone())).unwrap();
        let error = flow
            .invoke(
                "ambiguous",
                WorkflowArguments(crate::Inputs::from([("value".into(), 1.into())])),
                &mut ExecutionContext::default(),
            )
            .unwrap_err();
        assert!(
            matches!(&error, WorkflowRunError::WorkflowInputs { source }
                if source.to_string().contains("ambiguous workflow input name")),
            "{error}"
        );
        assert_eq!(shared.inputs.len(), 2);

        let mut deep = ValueType::Flow;
        for _ in 0..ValueType::MAX_DEPTH {
            deep = ValueType::List(Box::new(deep));
        }
        for ports in [
            vec![PortSpec::new(" ", ValueType::Any, true)],
            vec![PortSpec::new("x", ValueType::Any, true); 2],
            vec![PortSpec::new("deep", deep.clone(), true)],
        ] {
            let mut prepared = body();
            prepared.outputs = ports;
            assert!(FlowValue::new(prepared).is_err());
        }
        let inputs = WorkflowInputSchema {
            inputs: BTreeMap::from([(
                "x".into(),
                BTreeMap::from([(
                    "deep".into(),
                    WorkflowInput {
                        value_type: deep,
                        ..input.clone()
                    },
                )]),
            )]),
            ..Default::default()
        };
        assert!(matches!(
            business_error(&FlowValue::new(body().with_input_schema(inputs)).unwrap_err()),
            FlowValueBuildError::TypeDepth { .. }
        ));
        let inputs = WorkflowInputSchema {
            inputs: BTreeMap::from([(
                "x".into(),
                BTreeMap::from([(
                    "bound".into(),
                    WorkflowInput {
                        binding: InputBinding {
                            env: Some("invalid=name".into()),
                            ..Default::default()
                        },
                        ..input
                    },
                )]),
            )]),
            ..Default::default()
        };
        assert!(matches!(
            business_error(&FlowValue::new(body().with_input_schema(inputs)).unwrap_err()),
            FlowValueBuildError::InputBinding { .. }
        ));
    }

    #[test]
    fn native_invocation_validates_arguments_before_manual_callback_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let effects = Arc::new(AtomicUsize::new(0));
        let executions = effects.clone();
        let inputs = serde_json::from_value(json!({
            "inputs": {"input": {"value": {"type":"int", "required":true, "binding":{"secret":true}}}},
            "stdin": {}
        }))
        .unwrap();
        let flow = FlowValue::new(
            PreparedSubgraph::new(
                Vec::new(),
                vec![PortSpec::new("value", ValueType::Int64, true)],
                move |child| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    let argument = child.workflow_arguments().0["input.value"].clone();
                    assert!(argument.is_secret());
                    Ok(FlowOutputs::from([("value".into(), argument)]))
                },
            )
            .with_input_schema(inputs),
        )
        .unwrap();
        for arguments in [
            json!({}),
            json!({"unknown":1}),
            json!({"input.value":"wrong"}),
        ] {
            let error = flow
                .invoke(
                    "native",
                    WorkflowArguments::try_from(arguments).unwrap(),
                    &mut ExecutionContext::default(),
                )
                .unwrap_err();
            assert!(matches!(error, WorkflowRunError::WorkflowInputs { .. }));
            assert_eq!(effects.load(Ordering::SeqCst), 0);
        }
        let outputs = flow
            .invoke(
                "native",
                WorkflowArguments::try_from(json!({"input.value":1})).unwrap(),
                &mut ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(outputs["value"], json!(1));
        assert!(outputs["value"].is_secret());
        assert_eq!(effects.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn conditional_stdin_is_resolved_after_binding_at_invocation() {
        let flow = FlowValue::new(
            PreparedSubgraph::new(vec![], vec![], |context| {
                assert_eq!(
                    context.workflow_arguments().0["reader.value"],
                    json!("provided")
                );
                Ok(FlowOutputs::new())
            })
            .with_input_schema(WorkflowInputSchema {
                inputs: BTreeMap::from([(
                    "reader".into(),
                    BTreeMap::from([(
                        "value".into(),
                        WorkflowInput {
                            value_type: ValueType::String,
                            required: false,
                            binding: Default::default(),
                        },
                    )]),
                )]),
                stdin: BTreeMap::from([(
                    "reader".into(),
                    crate::StdinRequirement::UnlessInput("value".into()),
                )]),
            }),
        )
        .unwrap();
        assert!(
            flow.invoke("reader", Default::default(), &mut Default::default())
                .is_err()
        );
        flow.invoke(
            "reader",
            WorkflowArguments::try_from(json!({"reader.value":"provided"})).unwrap(),
            &mut Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn external_invocation_validates_outputs_including_required_presence() {
        let mut manifest = external_manifest();
        manifest.definition.outputs[0].name = "value".into();
        manifest.definition.outputs.push(
            serde_json::from_value(json!({
                "name":"optional", "node":"params", "port":"text", "optional":true
            }))
            .unwrap(),
        );
        for (outputs, valid, type_error) in [
            (FlowOutputs::new(), false, false),
            (
                FlowOutputs::from([("unknown".into(), 1.into())]),
                false,
                false,
            ),
            (
                FlowOutputs::from([("value".into(), "wrong".into())]),
                false,
                true,
            ),
            (FlowOutputs::from([("value".into(), 1.into())]), true, false),
        ] {
            let flow = FlowValue::external(
                &manifest,
                vec![
                    PortSpec::new("value", ValueType::Int64, true),
                    PortSpec::new("optional", ValueType::String, false),
                ],
                move |_, _| Ok(outputs.clone()),
            )
            .unwrap();
            let result = flow.invoke(
                "native",
                Default::default(),
                &mut ExecutionContext::default(),
            );
            assert_eq!(result.is_ok(), valid);
            if !valid {
                let error = result.unwrap_err();
                if type_error {
                    assert!(
                        matches!(error, WorkflowRunError::OutputType { definition_id, source, .. }
                        if definition_id.as_str() == "native" && source.expected == ValueType::Int64)
                    );
                } else {
                    assert!(
                        matches!(error, WorkflowRunError::InvalidOutput { definition_id, .. }
                        if definition_id.as_str() == "native")
                    );
                }
            }
        }
    }

    #[test]
    fn native_flow_helper_retains_real_node_ids_and_prepared_interfaces() {
        struct Never;
        impl crate::TaskNode for Never {
            fn execute(
                &self,
                _: crate::Inputs,
                _: &mut ExecutionContext,
            ) -> Result<crate::NodeResult, crate::NodeExecutionError> {
                panic!("wrapping a native Flow must not execute its nodes")
            }
        }
        let schema = serde_json::from_value(json!({
            "inputs": {"native": {"input": {"type":"flow", "required":true}}},
            "stdin": {}
        }))
        .unwrap();
        let native = Flow::from_plan(
            vec![crate::FlowNode {
                definition_id: "native".into(),
                node: Box::new(Never),
                metadata: NodePorts {
                    inputs: vec![PortSpec::new("input", ValueType::Flow, true)],
                    outputs: vec![PortSpec::new("value", ValueType::Flow, true)],
                }
                .into(),
                output_keys: Default::default(),
            }],
            crate::FlowPlan {
                connections: Vec::new().into(),
                dependencies: vec![Vec::new().into()].into(),
                execution_order: vec![0.into()].into(),
                outputs: vec![crate::FlowOutput {
                    name: "result".into(),
                    node_id: 0.into(),
                    port: "value".into(),
                    optional: false,
                    key: "native.value".into(),
                }]
                .into(),
                execution_domains: crate::ExecutionDomains::from_parts(
                    vec![crate::ExecutionDomain {
                        id: 0,
                        nodes: vec![0.into()].into(),
                        positions: vec![0].into(),
                        predecessors: Vec::new().into(),
                        successors: Vec::new().into(),
                        first_position: 0,
                        snapshot_visibility: crate::OutputVisibility::Borrowed(&[]),
                    }]
                    .into(),
                    vec![Vec::new().into()].into(),
                ),
            },
            schema,
        );
        let flow = FlowValue::from_flow(native).unwrap();
        assert!(flow.body().origin().is_none());
        assert_eq!(flow.body().nodes[0].id, "native");
        assert_eq!(flow.body().nodes[0].kind, "native.task");
        assert_eq!(
            flow.input_ports(),
            [PortSpec::new("native.input", ValueType::Flow, true)]
        );
        assert_eq!(
            flow.output_ports(),
            [PortSpec::new("result", ValueType::Flow, true)]
        );
    }

    #[test]
    fn portal_configuration_resolves_templates_preserves_secrets_and_validates_names() {
        let empty = PortalConfiguration::new(BTreeMap::new()).unwrap();
        assert!(empty.is_empty());
        assert!(empty.references().is_empty());
        assert_eq!(format!("{empty:?}"), "PortalConfiguration { .. }");

        let config = PortalConfiguration::new(BTreeMap::from([
            (
                "auth".into(),
                json!({"$template": "Bearer {{ source.token }}"}),
            ),
            ("window".into(), json!(4096)),
        ]))
        .unwrap();
        assert!(!config.is_empty());
        assert_eq!(
            config.references(),
            vec![crate::ContextReference::new("source.token", "portals.auth")]
        );

        let context = producer_context(ValueRef::from("synthetic-portal-secret").into_secret());
        let resolved = config.resolve(&context).unwrap();
        assert_eq!(resolved["window"], json!(4096));
        assert_eq!(
            resolved["auth"].as_str(),
            Some("Bearer synthetic-portal-secret")
        );
        assert!(resolved["auth"].is_secret());

        let missing = config.resolve(&ExecutionContext::default()).unwrap_err();
        assert!(matches!(
            missing,
            PortalConfigurationError::PortalTemplate { .. }
        ));
        let exec_err: crate::NodeExecutionError = missing.into();
        assert!(matches!(
            exec_err,
            crate::NodeExecutionError::PluginFailed { .. }
        ));

        let blank = PortalConfiguration::new(BTreeMap::from([(" ".into(), json!(1))])).unwrap_err();
        assert!(matches!(blank, PortalConfigurationError::PortalName { .. }));
        let build_err: NodeBuildError = blank.into();
        assert!(matches!(build_err, NodeBuildError::FactoryFailed { .. }));

        let bad_template =
            PortalConfiguration::new(BTreeMap::from([("bad".into(), json!({"$ref": 42}))]))
                .unwrap_err();
        assert!(matches!(
            bad_template,
            PortalConfigurationError::PortalTemplate { .. }
        ));
    }

    #[test]
    fn flow_value_bound_portals_override_caller_and_support_local_and_external_boundaries() {
        let local = FlowValue::new(PreparedSubgraph::new(
            vec![],
            vec![PortSpec::new("portals", ValueType::Object, true)],
            |context| {
                Ok(crate::FlowOutputs::from([(
                    "portals".into(),
                    ValueRef::object(
                        context
                            .portals()
                            .iter()
                            .map(|(k, v)| (k.as_str().into(), v.clone())),
                    ),
                )]))
            },
        ))
        .unwrap();

        assert!(local.portals().is_empty());
        assert_eq!(local.bind_portals(BTreeMap::new()).unwrap(), local);
        assert!(matches!(
            local.bind_portals(BTreeMap::from([(" ".into(), json!(1).into())])),
            Err(PortalConfigurationError::PortalName { .. })
        ));

        let first = local
            .bind_portals(BTreeMap::from([
                ("policy".into(), json!({"window": 100}).into()),
                ("shared".into(), json!("from-flow").into()),
            ]))
            .unwrap();
        assert_ne!(first, local);
        let second = first
            .bind_portals(BTreeMap::from([(
                "policy".into(),
                json!({"window": 200}).into(),
            )]))
            .unwrap();
        assert_ne!(second, first);
        assert_eq!(second.portals()["policy"], json!({"window": 200}));
        assert_eq!(second.portals()["shared"], json!("from-flow"));

        let mut caller = ExecutionContext::default();
        caller.set_portals(BTreeMap::from([
            ("host".into(), json!("keep").into()),
            ("policy".into(), json!({"window": 10}).into()),
        ]));
        let outputs = second
            .invoke("invoke", WorkflowArguments::default(), &mut caller)
            .unwrap();
        assert_eq!(
            outputs["portals"],
            json!({"host": "keep", "policy": {"window": 200}, "shared": "from-flow"})
        );
        assert_eq!(caller.portals()["policy"], json!({"window": 10}));

        let manifest = external_manifest();
        let external = FlowValue::external(
            &manifest,
            vec![PortSpec::new("answer", ValueType::String, true)],
            |context, _| {
                assert_eq!(context.portals()["host"], json!("keep"));
                assert_eq!(context.portals()["policy"], json!({"window": 300}));
                Ok(crate::FlowOutputs::from([(
                    "answer".into(),
                    json!("ok").into(),
                )]))
            },
        )
        .unwrap()
        .bind_portals(BTreeMap::from([(
            "policy".into(),
            json!({"window": 300}).into(),
        )]))
        .unwrap();
        let outputs = external
            .invoke(
                "external",
                WorkflowArguments(crate::Inputs::from([("text".into(), "hi".into())])),
                &mut caller,
            )
            .unwrap();
        assert_eq!(outputs["answer"], json!("ok"));
        assert_eq!(caller.portals()["policy"], json!({"window": 10}));
    }
}
