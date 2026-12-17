use crate::{Inputs, ValueType};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;
use snafu::{ResultExt, Snafu, ensure};
use std::{collections::BTreeMap, fmt};

pub const MAX_WORKFLOW_INPUT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowInterfaceVersion {
    #[serde(rename = "2026-10-11")]
    V2026_10_11,
    #[serde(rename = "2026-10-16")]
    V2026_10_16,
}

impl WorkflowInterfaceVersion {
    pub fn for_schema(schema: &WorkflowInputSchema) -> Self {
        if schema
            .inputs
            .values()
            .flat_map(|ports| ports.values())
            .any(|input| !input.binding.is_empty())
        {
            Self::V2026_10_16
        } else {
            Self::V2026_10_11
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowInterface {
    pub version: WorkflowInterfaceVersion,
    pub workflow_id: mf_telemetry::identity::WorkflowId,
    pub schema: WorkflowInputSchema,
}

impl WorkflowInterface {
    pub fn from_json(bytes: &[u8]) -> Result<Self, WorkflowInputError> {
        if bytes.len() > mf_telemetry::description::MAX_DESCRIPTION_BYTES {
            return TooLargeSnafu {
                limit: mf_telemetry::description::MAX_DESCRIPTION_BYTES,
            }
            .fail();
        }
        from_unique_json(bytes).context(JsonSnafu)
    }

    pub fn validate_for_description(
        &self,
        description: &mf_telemetry::description::WorkflowDescription,
    ) -> Result<(), WorkflowInputError> {
        use std::collections::BTreeSet;
        if self.version == WorkflowInterfaceVersion::V2026_10_11
            && WorkflowInterfaceVersion::for_schema(&self.schema) != self.version
        {
            return Err(invalid(
                String::new(),
                "input bindings require interface version 2026-10-16",
            ));
        }
        if self.workflow_id != description.workflow_id {
            return Err(invalid(
                String::new(),
                "graph and interface workflow identities disagree",
            ));
        }
        let incoming: BTreeSet<_> = description
            .data_edges
            .iter()
            .map(|edge| edge.to_node.as_str())
            .chain(
                description
                    .control_edges
                    .iter()
                    .map(|edge| edge.to_node.as_str()),
            )
            .chain(
                description
                    .order_edges
                    .iter()
                    .map(|edge| edge.to_node.as_str()),
            )
            .collect();
        let roots: BTreeSet<_> = description
            .nodes
            .iter()
            .filter(|node| {
                !incoming.contains(node.id.as_str())
                    && node.kind != crate::ROOT_SOURCE_ID
                    && node.kind != crate::PORTAL_SOURCE_ID
            })
            .map(|node| node.id.as_str())
            .collect();
        let declared: BTreeSet<_> = self.schema.inputs.keys().map(String::as_str).collect();
        if description.execution.is_some() && roots != declared {
            return Err(invalid(
                String::new(),
                "interface must describe every initial node exactly once",
            ));
        }
        if !declared.is_subset(&roots) {
            return Err(invalid(
                String::new(),
                "interface names a noninitial or unknown node",
            ));
        }
        let mut stdin = None;
        let mut names = std::collections::BTreeSet::new();
        for (node, ports) in &self.schema.inputs {
            for (name, input) in ports {
                if name.is_empty() {
                    return Err(invalid(pointer("", node), "empty input port name"));
                }
                let qualified = crate::output_id(node, name);
                if !names.insert(qualified.clone()) {
                    return Err(invalid(
                        pointer("", &qualified),
                        "ambiguous workflow input name",
                    ));
                }
                input.value_type.check_depth().context(TypeDepthSnafu {
                    path: pointer(&pointer("", node), name),
                })?;
                input.binding.validate(&qualified, &input.value_type)?;
            }
        }
        for (node, requirement) in &self.schema.stdin {
            if !declared.contains(node.as_str()) {
                return Err(invalid(
                    pointer("", node),
                    "stdin owner is not an initial node",
                ));
            }
            if let StdinRequirement::UnlessInput(input) = requirement
                && !self.schema.inputs[node].contains_key(input)
            {
                return Err(invalid(
                    pointer("", node),
                    "stdin condition names an unknown input",
                ));
            }
            if *requirement == StdinRequirement::Always && stdin.replace(node).is_some() {
                return Err(invalid(pointer("", node), "stdin has multiple owners"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StdinRequirement {
    Always,
    UnlessInput(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowInput {
    #[serde(rename = "type")]
    pub value_type: ValueType,
    pub required: bool,
    #[serde(default, skip_serializing_if = "InputBinding::is_empty")]
    pub binding: InputBinding,
}

/// Startup sources are resolved before execution and before input observation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_default",
        skip_serializing_if = "Option::is_none"
    )]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
}

fn present_default<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn is_false(value: &bool) -> bool {
    !value
}

impl InputBinding {
    pub fn is_empty(&self) -> bool {
        self.env.is_none()
            && self.default.is_none()
            && !self.secret
            && self.description.is_none()
            && self.schema.is_none()
    }

    /// Builds the effective JSON Schema for this input by merging the native type schema
    /// with any declared `description` and extra `schema` constraints.
    pub fn parameter_schema(&self, value_type: &ValueType) -> Value {
        let mut merged = crate::flow_properties::value_schema(value_type)
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(description) = &self.description {
            merged.insert("description".into(), Value::String(description.clone()));
        }
        if let Some(Value::Object(extra)) = &self.schema {
            for (key, value) in extra {
                merged.insert(key.clone(), value.clone());
            }
        }
        Value::Object(merged)
    }

    pub fn validate(&self, name: &str, value_type: &ValueType) -> Result<(), WorkflowInputError> {
        ensure!(
            !value_type.is_runtime_only()
                || (self.env.is_none() && self.default.is_none() && self.schema.is_none()),
            InvalidSnafu {
                path: pointer("", name),
                message: "runtime-only Flow inputs cannot use environment bindings, JSON defaults, or JSON schemas",
            }
        );
        if let Some(env) = &self.env
            && (env.is_empty() || env.contains(['=', '\0']))
        {
            return Err(invalid(
                pointer("", name),
                "invalid environment variable name",
            ));
        }
        if let Some(schema) = &self.schema {
            let path = pointer("", name);
            ensure!(
                schema.is_object(),
                InvalidSnafu {
                    path,
                    message: "parameter `schema` must be a JSON object",
                }
            );
            crate::json_schema::validate_schema(schema)
                .context(JsonSchemaSnafu { path: path.clone() })?;
            let merged = self.parameter_schema(value_type);
            crate::json_schema::validate_schema(&merged).context(JsonSchemaSnafu { path })?;
        }
        if let Some(value) = &self.default {
            value_type
                .validate_shared(&value.clone().into())
                .context(TypeMismatchSnafu {
                    path: pointer("", name),
                })?;
            if self.schema.is_some() {
                let path = pointer("", name);
                let merged = self.parameter_schema(value_type);
                let errors = crate::json_schema::validate_instance(&merged, value)
                    .context(JsonSchemaSnafu { path: path.clone() })?;
                ensure!(
                    errors.is_empty(),
                    InvalidSnafu {
                        path,
                        message: crate::json_schema::format_errors(&errors),
                    }
                );
            }
        }
        Ok(())
    }
}

impl WorkflowInput {
    /// Uses the same text representation for named arguments and environment values.
    pub fn parse_text(&self, text: &str) -> Result<crate::ValueRef, serde_json::Error> {
        let value = match &self.value_type {
            ValueType::String => crate::ValueRef::from(text),
            ValueType::Nullable(inner) if **inner == ValueType::String && text != "null" => {
                crate::ValueRef::from(text)
            }
            _ => from_unique_json::<Value>(text.as_bytes())?.into(),
        };
        Ok(if self.binding.secret {
            value.into_secret()
        } else {
            value
        })
    }

    /// Names the sources a caller could still use to supply this required input.
    ///
    /// Defaults cannot be missing here: a present default is always resolved, so only the
    /// command line and an optional environment variable remain actionable.
    pub fn missing_hint(&self, name: &str) -> String {
        match &self.binding.env {
            Some(variable) => format!(
                "required input was not provided; set environment variable {variable} or pass --{name}"
            ),
            None => format!("required input was not provided; pass --{name}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowInputSchema {
    pub inputs: BTreeMap<String, BTreeMap<String, WorkflowInput>>,
    pub stdin: BTreeMap<String, StdinRequirement>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct WorkflowArguments(pub Inputs);

#[derive(Debug, Snafu)]
pub enum WorkflowInputError {
    #[snafu(display("invalid workflow arguments: {source}"), visibility(pub))]
    Json { source: serde_json::Error },
    #[snafu(
        display("workflow input `{path}` requires valid JSON"),
        visibility(pub(super))
    )]
    TextValue {
        path: String,
        source: serde_json::Error,
    },
    #[snafu(
        display("workflow arguments exceed the {limit}-byte limit"),
        visibility(pub)
    )]
    TooLarge { limit: usize },
    #[snafu(display("workflow input `{path}`: {message}"), visibility(pub))]
    Invalid { path: String, message: String },
    #[snafu(display("workflow input `{path}`: {source}"), visibility(pub))]
    TypeDepth {
        path: String,
        source: crate::TypeDepthError,
    },
    #[snafu(display("workflow input `{path}`: {source}"), visibility(pub))]
    JsonSchema {
        path: String,
        source: crate::json_schema::JsonSchemaError,
    },
    #[snafu(display(
        "workflow input `{}`: expected {}, found {}",
        format!("{path}{}", source.path),
        source.expected,
        source.actual
    ), visibility(pub(super)))]
    TypeMismatch {
        path: String,
        source: crate::TypeMismatch,
    },
}

fn invalid(path: String, message: impl Into<String>) -> WorkflowInputError {
    let message: String = message.into();
    InvalidSnafu { path, message }.build()
}

pub(super) fn pointer(parent: &str, key: &str) -> String {
    format!("{parent}/{}", key.replace('~', "~0").replace('/', "~1"))
}

impl WorkflowArguments {
    pub(super) fn check_encoded_size(&self) -> Result<(), WorkflowInputError> {
        let bytes = serde_json::to_vec(self).context(JsonSnafu)?;
        Self::check_size(bytes.len())
    }

    pub(super) fn check_size(size: usize) -> Result<(), WorkflowInputError> {
        ensure!(
            size <= MAX_WORKFLOW_INPUT_BYTES,
            TooLargeSnafu {
                limit: MAX_WORKFLOW_INPUT_BYTES,
            }
        );
        Ok(())
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, WorkflowInputError> {
        Self::check_size(bytes.len())?;
        let value: UniqueValue = serde_json::from_slice(bytes).context(JsonSnafu)?;
        Self::try_from(value.0)
    }
}

impl TryFrom<Value> for WorkflowArguments {
    type Error = WorkflowInputError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let Value::Object(values) = value else {
            return Err(invalid(
                String::new(),
                "expected an object keyed by workflow input name",
            ));
        };
        let values = values
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect();
        Ok(Self(values))
    }
}

impl WorkflowArguments {
    /// Rewrites unqualified startup input names to their qualified `node.port`
    /// form.
    ///
    /// A dynamic caller sees the flat names in a body's [`crate::interface_properties`]
    /// and cannot synthesize `node.port` keys. Qualified names stay canonical, so
    /// repeated resolution is a no-op. An unqualified name must identify exactly
    /// one startup port; sharing it across nodes is ambiguous and rejected.
    pub fn qualify_inputs(
        &mut self,
        schema: &WorkflowInputSchema,
    ) -> Result<(), WorkflowInputError> {
        let mut renamed = Vec::new();
        for name in self.0.keys() {
            let qualified = schema.qualify_name(name)?;
            if qualified != *name {
                renamed.push((name.clone(), qualified));
            }
        }
        for (name, qualified) in renamed {
            if let Some(value) = self.0.remove(&name) {
                self.0.entry(qualified).or_insert(value);
            }
        }
        Ok(())
    }
}

impl WorkflowInputSchema {
    /// Normalizes a flat startup name without resolving values or external sources.
    pub fn qualify_name(&self, name: &str) -> Result<String, WorkflowInputError> {
        if name.contains('.') {
            return Ok(name.into());
        }
        let mut matches = self
            .inputs
            .iter()
            .filter(|(_, ports)| ports.contains_key(name))
            .map(|(node, _)| crate::output_id(node, name));
        match (matches.next(), matches.next()) {
            (Some(qualified), None) => Ok(qualified),
            (Some(_), Some(_)) => InvalidSnafu {
                path: pointer("", name),
                message: "ambiguous workflow input name",
            }
            .fail(),
            _ => Ok(name.into()),
        }
    }

    /// Checks supplied fields without requiring a complete invocation.
    pub fn validate_values(&self, arguments: &WorkflowArguments) -> Result<(), WorkflowInputError> {
        for (name, value) in &arguments.0 {
            let path = pointer("", name);
            let input = self
                .parameter(name)
                .ok_or_else(|| invalid(path.clone(), "unknown workflow input"))?;
            input
                .value_type
                .validate_shared(value)
                .context(TypeMismatchSnafu { path: path.clone() })?;
            if input.binding.schema.is_some() {
                let schema = input.binding.parameter_schema(&input.value_type);
                let json_value = serde_json::to_value(value).context(JsonSnafu)?;
                let errors = crate::json_schema::validate_instance(&schema, &json_value)
                    .context(JsonSchemaSnafu { path: path.clone() })?;
                ensure!(
                    errors.is_empty(),
                    InvalidSnafu {
                        path,
                        message: crate::json_schema::format_errors(&errors),
                    }
                );
            }
        }
        Ok(())
    }

    /// Checks supplied values and declarations without resolving external sources.
    pub fn validate(&self, arguments: &WorkflowArguments) -> Result<(), WorkflowInputError> {
        self.validate_values(arguments)?;
        for (node, ports) in &self.inputs {
            for (port, input) in ports {
                let name = crate::output_id(node, port);
                input.binding.validate(&name, &input.value_type)?;
                if input.required
                    && input.binding.env.is_none()
                    && input.binding.default.is_none()
                    && !arguments.0.contains_key(name.as_str())
                {
                    return Err(invalid(pointer("", &name), input.missing_hint(&name)));
                }
            }
        }
        Ok(())
    }

    /// Does not read sources; callers may inspect or forward arguments before execution.
    pub fn mark_secrets(&self, arguments: &mut WorkflowArguments) {
        for (node, ports) in &self.inputs {
            for (port, input) in ports {
                if input.binding.secret
                    && let Some(value) = arguments.0.get_mut(&crate::output_id(node, port))
                {
                    *value = value.clone().into_secret();
                }
            }
        }
    }

    pub fn parameter(&self, name: &str) -> Option<&WorkflowInput> {
        self.inputs.iter().find_map(|(node, ports)| {
            ports
                .iter()
                .find_map(|(port, input)| (crate::output_id(node, port) == name).then_some(input))
        })
    }

    pub fn stdin_owner<'a>(
        &'a self,
        arguments: &WorkflowArguments,
    ) -> Result<Option<&'a str>, WorkflowInputError> {
        let mut owner = None;
        for (node, requirement) in &self.stdin {
            let required = match requirement {
                StdinRequirement::Always => true,
                StdinRequirement::UnlessInput(input) => !arguments
                    .0
                    .contains_key(crate::output_id(node, input).as_str()),
            };
            if required && let Some(previous) = owner.replace(node.as_str()) {
                return Err(invalid(
                    pointer("", node),
                    format!("stdin is already required by node `{previous}`"),
                ));
            }
        }
        Ok(owner)
    }

    pub fn validate_stdin(
        &self,
        arguments: &WorkflowArguments,
        stdin_available: bool,
    ) -> Result<(), WorkflowInputError> {
        if let Some(node) = self.stdin_owner(arguments)?
            && !stdin_available
        {
            return Err(invalid(
                pointer("", node),
                "required stdin resource is unavailable",
            ));
        }
        Ok(())
    }
}

pub struct UniqueValue(pub Value);

/// Decodes JSON with unique object keys; callers bound the input before decoding.
pub fn from_unique_json<T: de::DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    let value: UniqueValue = serde_json::from_slice(bytes)?;
    serde_json::from_value(value.0)
}

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = UniqueValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object keys")
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|number| UniqueValue(Value::Number(number)))
                    .ok_or_else(|| E::custom("nonfinite JSON number"))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate object key"));
                    }
                    let UniqueValue(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parameter_schema_validation_checks_schema_defaults_and_values() {
        let non_object = InputBinding {
            schema: Some(json!(true)),
            ..InputBinding::default()
        };
        assert!(matches!(
            non_object.validate("flag", &ValueType::Boolean),
            Err(WorkflowInputError::Invalid { .. })
        ));

        let malformed = InputBinding {
            schema: Some(json!({"type": "bogus"})),
            ..InputBinding::default()
        };
        assert!(matches!(
            malformed.validate("flag", &ValueType::String),
            Err(WorkflowInputError::JsonSchema { .. })
        ));

        let bad_default = InputBinding {
            default: Some(json!("other")),
            schema: Some(json!({"enum": ["add", "sub"]})),
            ..InputBinding::default()
        };
        assert!(matches!(
            bad_default.validate("op", &ValueType::String),
            Err(WorkflowInputError::Invalid { .. })
        ));

        let valid = InputBinding {
            default: Some(json!("add")),
            description: Some("Operation name".into()),
            schema: Some(json!({"enum": ["add", "sub"]})),
            ..InputBinding::default()
        };
        valid.validate("op", &ValueType::String).unwrap();
        assert_eq!(
            valid.parameter_schema(&ValueType::String),
            json!({"type": "string", "description": "Operation name", "enum": ["add", "sub"]})
        );

        let schema = WorkflowInputSchema {
            inputs: BTreeMap::from([(
                "params".into(),
                BTreeMap::from([(
                    "op".into(),
                    WorkflowInput {
                        value_type: ValueType::String,
                        required: true,
                        binding: valid,
                    },
                )]),
            )]),
            stdin: BTreeMap::new(),
        };
        schema
            .validate_values(&WorkflowArguments::try_from(json!({"params.op": "sub"})).unwrap())
            .unwrap();
        let err = schema
            .validate_values(&WorkflowArguments::try_from(json!({"params.op": "mul"})).unwrap())
            .unwrap_err();
        assert!(matches!(err, WorkflowInputError::Invalid { .. }));
    }
}
