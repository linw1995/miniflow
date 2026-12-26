mod ext;
mod value;

use cel_core::{CelType, Env, MapActivation, Program};
use mf_runtime::{
    Inputs, NodeBuildError, NodeExecutionError, NodePortContract, NodePorts, NodeRegistration,
    Outputs, PortSpec, TaskNode, ValueType, deserialize_config,
};
use serde::Deserialize;
use serde_json::Value;
use snafu::{ResultExt, Snafu};
use std::{collections::BTreeMap, error::Error};
use value::{cel_to_json, json_to_cel};

pub const KIND: &str = "builtin.code";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    language: String,
    inputs: BTreeMap<String, Value>,
    code: Value,
}

#[derive(Debug, Snafu)]
enum CodeBuildError {
    #[snafu(display("{message}"))]
    InvalidConfig { message: String },
    #[snafu(display("input `{input}`: {source}"))]
    InputDescriptor {
        input: String,
        source: mf_runtime::TypeDescriptorError,
    },
    #[snafu(display("input `{input}`: {source}"))]
    InputType {
        input: String,
        source: CodeTypeError,
    },
    #[snafu(display("output `{output}`: {source}"))]
    OutputType {
        output: String,
        source: CodeTypeError,
    },
    #[snafu(display("output `{output}`: {source}"))]
    Compile {
        output: String,
        source: cel_core::CompileError,
    },
    #[snafu(display("output `{output}`: {source}"))]
    Depth {
        output: String,
        source: mf_runtime::TypeDepthError,
    },
}

impl From<CodeBuildError> for NodeBuildError {
    fn from(source: CodeBuildError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

#[derive(Debug, Snafu)]
enum CodeExecutionError {
    #[snafu(display("input `{input}`: {source}"))]
    ConvertInput {
        input: String,
        source: value::ConversionError,
    },
    #[snafu(display("output `{output}`: {source}"))]
    ConvertOutput {
        output: String,
        source: value::ConversionError,
    },
}

impl From<CodeExecutionError> for NodeExecutionError {
    fn from(source: CodeExecutionError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

fn invalid(message: impl Into<String>) -> NodeBuildError {
    InvalidConfigSnafu {
        message: message.into(),
    }
    .build()
    .into()
}

fn execution_error(message: impl Into<String>) -> NodeExecutionError {
    mf_runtime::NodeExecutionFailedSnafu {
        message: message.into(),
    }
    .build()
}

#[derive(Debug, Snafu)]
enum CodeTypeError {
    #[snafu(display("unsupported Code input type"))]
    UnsupportedInput,
    #[snafu(display("unsupported inferred CEL result type `{value_type}`"))]
    UnsupportedResult { value_type: CelType },
}

fn cel_type(value_type: &ValueType) -> Result<CelType, CodeTypeError> {
    Ok(match value_type {
        ValueType::Any => CelType::Dyn,
        ValueType::Object => CelType::map(CelType::String, CelType::Dyn),
        ValueType::Array => CelType::list(CelType::Dyn),
        ValueType::Uint64 => CelType::UInt,
        ValueType::Null => CelType::Null,
        ValueType::Boolean => CelType::Bool,
        ValueType::Int64 => CelType::Int,
        ValueType::Float64 => CelType::Double,
        ValueType::String => CelType::String,
        ValueType::List(inner) => CelType::list(cel_type(inner)?),
        ValueType::Map(inner) => CelType::map(CelType::String, cel_type(inner)?),
        _ => return UnsupportedInputSnafu.fail(),
    })
}

fn result_type(cel_type: &CelType) -> Result<ValueType, CodeTypeError> {
    match cel_type {
        CelType::Dyn => Ok(ValueType::Any),
        CelType::UInt => Ok(ValueType::Uint64),
        CelType::Null => Ok(ValueType::Null),
        CelType::Bool => Ok(ValueType::Boolean),
        CelType::Int => Ok(ValueType::Int64),
        CelType::Double => Ok(ValueType::Float64),
        CelType::String => Ok(ValueType::String),
        CelType::List(inner) => Ok(ValueType::List(Box::new(result_type(inner)?))),
        // Map macros such as `transformMap` accumulate into an untyped map, so the
        // checker reports `dyn` keys even when every produced key is a string.
        // The JSON conversion still rejects non-string keys at execution time.
        CelType::Map(key, value) if matches!(key.as_ref(), CelType::String | CelType::Dyn) => {
            Ok(ValueType::Map(Box::new(result_type(value)?)))
        }
        _ => UnsupportedResultSnafu {
            value_type: cel_type.clone(),
        }
        .fail(),
    }
}

fn valid_identifier(name: &str) -> bool {
    let Ok(ast) = Env::with_standard_library().parse_only(name) else {
        return false;
    };
    matches!(&ast.expr().node, cel_core::types::Expr::Ident(parsed) if parsed == name)
}

struct CheckedOutput {
    program: Program,
    value_type: ValueType,
}

struct CodeNode {
    inputs: BTreeMap<String, ValueType>,
    outputs: BTreeMap<String, CheckedOutput>,
}

impl TaskNode for CodeNode {
    fn execute(
        &self,
        inputs: Inputs,
        _ctx: &mut mf_runtime::ExecutionContext,
    ) -> Result<mf_runtime::NodeResult, NodeExecutionError> {
        for name in inputs.keys() {
            if !self.inputs.contains_key(name) {
                return Err(execution_error(format!("undeclared input `{name}`")));
            }
        }
        let mut activation = MapActivation::new();
        for (name, value_type) in &self.inputs {
            let name = name.as_str();
            let value = inputs
                .get(name)
                .ok_or_else(|| execution_error(format!("missing input `{name}`")))?;
            let converted =
                json_to_cel(value, value_type, "", 1).context(ConvertInputSnafu { input: name })?;
            activation.insert(name, converted);
        }
        let mut outputs = Outputs::new();
        for (name, output) in &self.outputs {
            let name = name.as_str();
            let result = output.program.eval(&activation);
            let converted = cel_to_json(&result, &output.value_type, "", 1)
                .context(ConvertOutputSnafu { output: name })?;
            outputs.insert(name.to_owned(), converted.inherit_secrets(inputs.values()));
        }
        Ok(outputs.into())
    }
}
impl NodePortContract for CodeNode {
    fn ports(&self) -> NodePorts {
        NodePorts {
            inputs: self
                .inputs
                .iter()
                .map(|(name, value_type)| PortSpec::owned(name, value_type.clone(), true))
                .collect(),
            outputs: self
                .outputs
                .iter()
                .map(|(name, output)| PortSpec::owned(name, output.value_type.clone(), true))
                .collect(),
        }
    }
}

fn cel_env() -> Env {
    Env::with_standard_library()
        .with_extension(cel_core::ext::string_extension())
        .with_extension(ext::list_extension())
        .with_extension(ext::json_extension())
}

fn factory(config: Value) -> Result<mf_runtime::PreparedNode, NodeBuildError> {
    let config: Config = deserialize_config(config)?;
    if config.language != "cel" {
        return Err(invalid(format!(
            "unsupported language `{}`",
            config.language
        )));
    }
    let mut env = cel_env();
    let mut inputs = BTreeMap::new();
    for (name, descriptor) in &config.inputs {
        if !valid_identifier(name) {
            return Err(invalid(format!("invalid input name `{name}`")));
        }
        let value_type = ValueType::parse_descriptor(descriptor)
            .context(InputDescriptorSnafu { input: name })?;
        let native_type = cel_type(&value_type).context(InputTypeSnafu { input: name })?;
        env = env.with_variable(name, native_type);
        inputs.insert(name.clone(), value_type);
    }
    let code = config
        .code
        .as_object()
        .filter(|code| !code.is_empty())
        .ok_or_else(|| invalid("code must map output names to CEL expressions"))?;
    let mut outputs = BTreeMap::new();
    for (name, expression) in code {
        if !valid_identifier(name) {
            return Err(invalid(format!("invalid output name `{name}`")));
        }
        let expression = expression
            .as_str()
            .filter(|expression| !expression.trim().is_empty())
            .ok_or_else(|| invalid(format!("output `{name}` requires a nonblank expression")))?;
        let ast = env
            .compile(expression)
            .context(CompileSnafu { output: name })?;
        let inferred = ast
            .result_type()
            .ok_or_else(|| invalid(format!("output `{name}` has no inferred type")))?;
        let value_type = result_type(inferred).context(OutputTypeSnafu { output: name })?;
        value_type
            .check_depth()
            .context(DepthSnafu { output: name })?;
        let program = env.program(&ast).context(CompileSnafu { output: name })?;
        outputs.insert(
            name.clone(),
            CheckedOutput {
                program,
                value_type,
            },
        );
    }
    mf_runtime::PreparedNode::new(
        CodeNode { inputs, outputs },
        mf_runtime::NodeMetadata::default(),
    )
}

inventory::submit! {
    NodeRegistration { kind: KIND, factory: mf_runtime::NodeFactory::Plain(factory) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_input_types_preserve_descriptor_sources() {
        let error = factory(serde_json::json!({
            "language": "cel", "inputs": {"item": {"list": "unknown"}},
            "code": {"result": "item"}
        }))
        .err()
        .unwrap();
        let mut source: &(dyn Error + 'static) = &error;
        loop {
            if let Some(error) = source.downcast_ref::<mf_runtime::TypeDescriptorError>() {
                assert!(
                    matches!(error, mf_runtime::TypeDescriptorError::UnsupportedName { name } if name == "unknown")
                );
                break;
            }
            source = source
                .source()
                .expect("descriptor error must remain in the source chain");
        }
    }

    use serde_json::json;

    fn find_source<'a, T: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a T> {
        let mut current = Some(error);
        while let Some(error) = current {
            if let Some(source) = error.downcast_ref::<T>() {
                return Some(source);
            }
            current = error.source();
        }
        None
    }

    #[test]
    fn preserves_typed_cel_compile_and_evaluation_errors() {
        let config = |expression| {
            serde_json::json!({
                "language": "cel", "inputs": {"x": "int"}, "code": {"result": expression}
            })
        };
        let error = factory(config("unknown + 1")).err().unwrap();
        assert!(find_source::<cel_core::CompileError>(&error).is_some());
        let prepared = factory(config("x / 0")).unwrap();
        let error = prepared
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("x".into(), 1.into())]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap_err();
        assert!(find_source::<cel_core::EvalError>(&error).is_some());
        assert!(error.to_string().contains("output `result`"));
    }
    #[test]
    fn registers_one_code_kind_and_infers_instance_ports() {
        let registry = mf_runtime::NodeRegistry::from_inventory().unwrap();
        let registration = registry.get(KIND).unwrap();
        for (config, expected_input, expected_output) in [
            (
                json!({"language":"cel","inputs":{"amount":"int"},"code":{"doubled":"amount * 2"}}),
                ValueType::Int64,
                ValueType::Int64,
            ),
            (
                json!({"language":"cel","inputs":{"items":{"list":"int"}},"code":{"doubled":"items.map(x, x * 2)"}}),
                ValueType::List(Box::new(ValueType::Int64)),
                ValueType::List(Box::new(ValueType::Int64)),
            ),
            (
                json!({"language":"cel","inputs":{"values":{"map":"int"}},"code":{"count":"values['a']"}}),
                ValueType::Map(Box::new(ValueType::Int64)),
                ValueType::Int64,
            ),
        ] {
            let node = registration.instantiate(config).unwrap();
            let ports = &node.metadata.ports;
            assert_eq!(ports.inputs[0].value_type, expected_input);
            assert_eq!(ports.outputs[0].value_type, expected_output);
        }
    }

    #[test]
    fn infers_structured_list_addition_and_nested_dynamic_ports() {
        for descriptor in [json!({"list": "object"}), json!({"list": {"map": "any"}})] {
            let node = factory(json!({
                "language": "cel",
                "inputs": {"left": descriptor, "right": descriptor},
                "code": {"value": "left + right"}
            }))
            .unwrap();
            let output_type = &node.metadata.ports.outputs[0].value_type;
            assert_eq!(
                output_type,
                &ValueType::List(Box::new(ValueType::Map(Box::new(ValueType::Any))))
            );
            assert!(output_type.is_assignable_to(&ValueType::List(Box::new(ValueType::Object))));
        }
    }

    #[test]
    fn rejects_invalid_language_and_config_shapes() {
        for config in [
            json!({"language":"rust","inputs":{},"code":"fn main() {}"}),
            json!({"language":"cel","inputs":{},"code":{}}),
            json!({"language":"cel","inputs":{"a.b":"int"},"code":{"result":"1"}}),
            json!({"language":"cel","inputs":{},"code":{"bad.name":"1"}}),
            json!({"language":"cel","inputs":{},"code":{"result":"  "}}),
            json!({"language":"cel","inputs":{},"code":{"result":"1"},"extra":true}),
        ] {
            assert!(factory(config.clone()).is_err(), "{config}");
        }
        let mut too_deep = json!("int");
        for _ in 0..ValueType::MAX_DEPTH {
            too_deep = json!({"list": too_deep});
        }
        assert!(
            factory(json!({
                "language": "cel",
                "inputs": {"items": too_deep},
                "code": {"result": "1"}
            }))
            .is_err()
        );
    }

    #[test]
    fn reports_invalid_descriptors_and_names() {
        for (descriptor, expected) in [
            (json!({"set": "int"}), "unsupported type constructor"),
            (json!("usize"), "unsupported Code input type"),
            (json!({"list": "float"}), "unsupported Code input type"),
            (
                json!({"map": {"nullable": "string"}}),
                "unsupported Code input type",
            ),
            (json!(["int"]), "type must be"),
            (json!({"list": "int", "map": "int"}), "type must be"),
        ] {
            let error = factory(json!({
                "language": "cel",
                "inputs": {"item": descriptor},
                "code": {"result": "1"}
            }))
            .err()
            .unwrap()
            .to_string();
            assert!(error.contains("input `item`") && error.contains(expected));
        }
        let error = factory(json!({
            "language": "cel",
            "inputs": {"two words": "int"},
            "code": {"result": "1"}
        }))
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("invalid input name"));
    }

    #[test]
    fn maps_each_supported_input_and_output_type() {
        for (input_type, expression, expected) in [
            ("null", "value", ValueType::Null),
            ("bool", "value", ValueType::Boolean),
            ("int", "value", ValueType::Int64),
            ("uint", "value", ValueType::Uint64),
            ("any", "value", ValueType::Any),
            ("object", "value", ValueType::Map(Box::new(ValueType::Any))),
            ("array", "value", ValueType::List(Box::new(ValueType::Any))),
            ("int", "dyn(value)", ValueType::Any),
            ("int", "int(dyn(value))", ValueType::Int64),
            (
                "int",
                "[value, 'x']",
                ValueType::List(Box::new(ValueType::Any)),
            ),
            ("double", "value", ValueType::Float64),
            ("string", "value", ValueType::String),
        ] {
            let node = factory(json!({
                "language": "cel",
                "inputs": {"value": input_type},
                "code": {"result": expression}
            }))
            .unwrap();
            assert_eq!(node.metadata.ports.outputs[0].value_type, expected);
        }
        let node = factory(json!({
            "language": "cel",
            "inputs": {},
            "code": {"result": "{'count': 1}"}
        }))
        .unwrap();
        assert_eq!(
            node.metadata.ports.outputs[0].value_type,
            ValueType::Map(Box::new(ValueType::Int64))
        );
    }

    #[test]
    fn explicitly_converts_text_to_inferred_numeric_outputs() {
        for (expression, expected_type, valid, invalid) in [
            (
                "int(text)",
                ValueType::Int64,
                vec![("42", json!(42)), ("-7", json!(-7))],
                vec!["", "invalid", "2.5", "9223372036854775808"],
            ),
            (
                "double(text)",
                ValueType::Float64,
                vec![("2.5", json!(2.5)), ("1e3", json!(1000.0))],
                vec!["", "invalid", "NaN", "Infinity"],
            ),
        ] {
            let node = factory(
                json!({"language":"cel", "inputs":{"text":"string"}, "code":{"number":expression}}),
            )
            .unwrap();
            assert_eq!(node.metadata.ports.outputs[0].value_type, expected_type);
            let execute = |text: &str| {
                node.execution.as_task_node().unwrap().execute(
                    Inputs::from([("text".into(), text.into())]),
                    &mut mf_runtime::ExecutionContext::default(),
                )
            };
            for (text, expected) in valid {
                assert_eq!(execute(text).unwrap().outputs["number"], expected);
            }
            for text in invalid {
                assert!(execute(text).is_err(), "{expression}: {text}");
            }
        }
    }

    #[test]
    fn evaluates_scalar_and_collection_outputs_from_one_activation() {
        let node = factory(json!({
            "language": "cel",
            "inputs": {
                "amount": "int",
                "items": {"list": "int"},
                "values": {"map": "int"},
                "nothing": "null"
            },
            "code": {
                "doubled": "amount * 2",
                "list": "items.map(x, x * 2)",
                "map": "values",
                "empty": "nothing"
            }
        }))
        .unwrap();
        let outputs = node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(
                Inputs::from([
                    ("amount".into(), json!(21).into()),
                    ("items".into(), json!([1, 2]).into()),
                    ("values".into(), json!({"a": 3}).into()),
                    ("nothing".into(), Value::Null.into()),
                ]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap()
            .outputs;
        assert_eq!(outputs["doubled"], json!(42));
        assert_eq!(outputs["list"], json!([2, 4]));
        assert_eq!(outputs["map"], json!({"a": 3}));
        assert_eq!(outputs["empty"], Value::Null);
    }

    #[test]
    fn checks_inputs_even_when_called_without_a_workflow() {
        let node = factory(json!({
            "language": "cel",
            "inputs": {"items": {"list": {"map": "int"}}},
            "code": {"result": "items"}
        }))
        .unwrap();
        for (inputs, expected) in [
            (Inputs::new(), "missing input `items`"),
            (
                Inputs::from([("extra".into(), json!(1).into())]),
                "undeclared input `extra`",
            ),
            (
                Inputs::from([("items".into(), json!(null).into())]),
                "expected list",
            ),
            (
                Inputs::from([("items".into(), json!([{"a/b": 1}, {"a~b": false}]).into())]),
                "path `/1/a~0b`",
            ),
            (
                Inputs::from([("items".into(), json!([{"a": "wrong"}]).into())]),
                "path `/0/a`",
            ),
        ] {
            let error = node
                .execution
                .as_task_node()
                .expect("expected task execution")
                .execute(inputs, &mut mf_runtime::ExecutionContext::default())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        let int_node = factory(json!({
            "language": "cel",
            "inputs": {"amount": "int"},
            "code": {"result": "amount"}
        }))
        .unwrap();
        let error = int_node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(
                Inputs::from([("amount".into(), json!(u64::MAX).into())]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("input `amount`") && error.contains("expected int64"));
    }

    #[test]
    fn reports_evaluation_errors_without_returning_earlier_outputs() {
        let node = factory(json!({
            "language": "cel",
            "inputs": {"divisor": "int"},
            "code": {"first": "1", "second": "1 / divisor"}
        }))
        .unwrap();
        let error = node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(
                Inputs::from([("divisor".into(), json!(0).into())]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("output `second`"), "{error}");
    }

    #[test]
    fn concatenates_structured_and_heterogeneous_lists() {
        let record = json!({"call_id": "same", "node": {"path": [{"index": 1}]}, "usage": null});
        for (descriptor, left, right) in [
            (
                json!({"list": "object"}),
                json!([]),
                json!([record.clone(), {}]),
            ),
            (
                json!({"list": "object"}),
                json!([record.clone()]),
                json!([record]),
            ),
            (
                json!({"list": "any"}),
                json!([null, true, "text"]),
                json!([[], {}, u64::MAX]),
            ),
            (json!("array"), json!([]), json!([])),
        ] {
            let node = factory(json!({
                "language":"cel", "inputs":{"left":descriptor,"right":descriptor},
                "code":{"value":"left + right"}
            }))
            .unwrap();
            let mut expected = left.as_array().unwrap().clone();
            expected.extend(right.as_array().unwrap().iter().cloned());
            let result = node
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("left".into(), left.into()), ("right".into(), right.into())]),
                    &mut Default::default(),
                )
                .unwrap();
            assert_eq!(result.outputs["value"], json!(expected));
        }
    }

    #[test]
    fn dynamic_failures_preserve_output_context_and_atomicity() {
        for (expression, typed_source) in [
            ("value + 1", true),
            ("dyn([{'a~/b': b'bytes'}])", false),
            ("dyn({1: value})", false),
        ] {
            let node = factory(json!({
                "language":"cel", "inputs":{"value":"any"},
                "code":{"first":"1", "second":expression}
            }))
            .unwrap();
            let error = node
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("value".into(), "text".into())]),
                    &mut Default::default(),
                )
                .unwrap_err();
            assert!(error.to_string().contains("output `second`"), "{error}");
            if typed_source {
                assert!(find_source::<cel_core::EvalError>(&error).is_some());
            } else {
                assert!(find_source::<value::ConversionError>(&error).is_some());
            }
            if expression.contains("a~/b") {
                assert!(error.to_string().contains("/0/a~0~1b"), "{error}");
            }
        }
    }

    #[test]
    fn explicitly_propagates_nested_secrets_to_all_outputs() {
        let node = factory(json!({
            "language":"cel", "inputs":{"value":"object"},
            "code":{"derived":"value.token + '-suffix'", "independent":"42", "nested":"[value]"}
        }))
        .unwrap();
        for secret in [false, true] {
            let token = mf_runtime::ValueRef::from("synthetic-token");
            let token = if secret { token.into_secret() } else { token };
            let input = mf_runtime::ValueRef::object([("token".into(), token)]);
            let result = node
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("value".into(), input)]),
                    &mut Default::default(),
                )
                .unwrap();
            assert_eq!(result.outputs["derived"], json!("synthetic-token-suffix"));
            assert_eq!(result.outputs["independent"], json!(42));
            for value in result.outputs.values() {
                assert_eq!(value.is_secret(), secret);
                if secret {
                    assert_eq!(value.redacted(), json!("[REDACTED]"));
                }
            }
        }
    }

    #[test]
    fn accepts_large_expressions_payloads_and_collections() {
        let expression = format!("1 + 1{}", " ".repeat(16 * 1024));
        let node = factory(json!({
            "language": "cel",
            "inputs": {},
            "code": {"result": expression}
        }))
        .unwrap();
        let result = node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(Inputs::new(), &mut mf_runtime::ExecutionContext::default())
            .unwrap();
        assert_eq!(result.outputs["result"], json!(2));

        let node = factory(json!({
            "language": "cel",
            "inputs": {"payload": "string"},
            "code": {"result": "payload + payload"}
        }))
        .unwrap();
        let payload = "x".repeat(2 * 1024 * 1024);
        let result = node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(
                Inputs::from([("payload".into(), payload.clone().into())]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(
            result.outputs["result"].as_str().map(str::len),
            Some(2 * payload.len())
        );

        let node = factory(json!({
            "language": "cel",
            "inputs": {"items": {"list": "int"}},
            "code": {"value": "items + items"}
        }))
        .unwrap();
        let result = node
            .execution
            .as_task_node()
            .expect("expected task execution")
            .execute(
                Inputs::from([("items".into(), json!(vec![1; 20_000]).into())]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(result.outputs["value"].as_array().unwrap().len(), 40_000);
    }

    #[test]
    fn infers_boolean_and_nested_collection_results() {
        let node = factory(json!({
            "language": "cel",
            "inputs": {"amount": "int"},
            "code": {
                "boolean": "amount > 0",
                "nested": "[{'count': amount}]"
            }
        }))
        .unwrap();
        let ports = node.metadata.ports;
        let types: BTreeMap<_, _> = ports
            .outputs
            .iter()
            .map(|port| (port.name.as_ref(), &port.value_type))
            .collect();
        assert_eq!(types["boolean"], &ValueType::Boolean);
        assert_eq!(
            types["nested"],
            &ValueType::List(Box::new(ValueType::Map(Box::new(ValueType::Int64))))
        );
    }

    #[test]
    fn rejects_static_errors_and_non_json_result_types() {
        for expression in [
            "missing + 1",
            "amount + 'x'",
            "amount *",
            "b'bytes'",
            "{1: 2}",
        ] {
            let error = factory(json!({
                "language": "cel",
                "inputs": {"amount": "int"},
                "code": {"result": expression}
            }))
            .err()
            .unwrap()
            .to_string();
            assert!(error.contains("output `result`"), "{expression}: {error}");
        }
    }

    #[test]
    fn supports_string_list_and_json_extensions() {
        let node = factory(json!({
            "language": "cel",
            "inputs": {
                "text": "string",
                "words": {"list": "string"},
                "nested": {"list": {"list": "string"}},
                "numbers": {"list": "int"},
                "uints": {"list": "uint"},
                "doubles": {"list": "double"},
                "flags": {"list": "bool"},
                "payload": "any"
            },
            "code": {
                "trimmed": "text.trim()",
                "sub": "text.trim().substring(0, 3)",
                "joined": "words.distinct().sort().join(', ')",
                "sliced": "words.slice(1, 3)",
                "flattened": "nested.flatten()",
                "total": "numbers.sum()",
                "empty_sum": "[].sum()",
                "sorted_ints": "numbers.distinct().sort()",
                "sorted_uints": "uints.sort()",
                "sorted_doubles": "doubles.sort()",
                "sorted_flags": "flags.sort()",
                "empty_sort": "[].sort()",
                "empty_distinct": "[].distinct()",
                "encoded": "json.encode(payload)"
            }
        }))
        .unwrap();
        let ports: BTreeMap<_, _> = node
            .metadata
            .ports
            .outputs
            .iter()
            .map(|port| (port.name.as_ref(), &port.value_type))
            .collect();
        assert_eq!(ports["trimmed"], &ValueType::String);
        assert_eq!(ports["joined"], &ValueType::String);
        assert_eq!(
            ports["sliced"],
            &ValueType::List(Box::new(ValueType::String))
        );
        assert_eq!(
            ports["flattened"],
            &ValueType::List(Box::new(ValueType::Any))
        );
        assert_eq!(ports["total"], &ValueType::Int64);
        assert_eq!(ports["empty_sum"], &ValueType::Int64);
        assert_eq!(ports["encoded"], &ValueType::String);

        let result = node
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("text".into(), json!("  αβγδ  ").into()),
                    ("words".into(), json!(["b", "a", "b", "c"]).into()),
                    ("nested".into(), json!([["x"], [], ["y", "z"]]).into()),
                    ("numbers".into(), json!([3, 1, 3, -2]).into()),
                    ("uints".into(), json!([9, 2, 5]).into()),
                    ("doubles".into(), json!([2.5, -1.0, 0.5]).into()),
                    ("flags".into(), json!([true, false, true]).into()),
                    (
                        "payload".into(),
                        json!({"b": [1, true, null], "a": "ok"}).into(),
                    ),
                ]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(result.outputs["trimmed"], json!("αβγδ"));
        assert_eq!(result.outputs["sub"], json!("αβγ"));
        assert_eq!(result.outputs["joined"], json!("a, b, c"));
        assert_eq!(result.outputs["sliced"], json!(["a", "b"]));
        assert_eq!(result.outputs["flattened"], json!(["x", "y", "z"]));
        assert_eq!(result.outputs["total"], json!(5));
        assert_eq!(result.outputs["empty_sum"], json!(0));
        assert_eq!(result.outputs["sorted_ints"], json!([-2, 1, 3]));
        assert_eq!(result.outputs["sorted_uints"], json!([2, 5, 9]));
        assert_eq!(result.outputs["sorted_doubles"], json!([-1.0, 0.5, 2.5]));
        assert_eq!(result.outputs["sorted_flags"], json!([false, true, true]));
        assert_eq!(result.outputs["empty_sort"], json!([]));
        assert_eq!(result.outputs["empty_distinct"], json!([]));
        assert_eq!(
            result.outputs["encoded"],
            json!(r#"{"a":"ok","b":[1,true,null]}"#)
        );
    }

    #[test]
    fn list_and_json_extensions_reject_invalid_runtime_inputs() {
        let cases = [
            (
                json!({"xs": {"list": "int"}}),
                "xs.slice(-1, 1)",
                json!({"xs": [1, 2]}),
                "out of range",
            ),
            (
                json!({"xs": {"list": "int"}}),
                "xs.slice(2, 1)",
                json!({"xs": [1, 2]}),
                "invalid slice range",
            ),
            (
                json!({"xs": {"list": "int"}}),
                "xs.slice(0, 3)",
                json!({"xs": [1, 2]}),
                "out of range",
            ),
            (
                json!({"xs": "array"}),
                "xs.flatten()",
                json!({"xs": [[1], "not-a-list"]}),
                "flatten()",
            ),
            (
                json!({"xs": "array"}),
                "xs.sort()",
                json!({"xs": [1, "two"]}),
                "homogeneous",
            ),
            (
                json!({"u": "uint"}),
                "[dyn(u), dyn('x')].sort()",
                json!({"u": 1}),
                "homogeneous",
            ),
            (
                json!({}),
                "[dyn(1.0), dyn('x')].sort()",
                json!({}),
                "homogeneous",
            ),
            (
                json!({}),
                "[dyn('a'), dyn(1)].sort()",
                json!({}),
                "homogeneous",
            ),
            (
                json!({}),
                "[dyn(true), dyn(1)].sort()",
                json!({}),
                "homogeneous",
            ),
            (
                json!({"xs": "array"}),
                "xs.sort()",
                json!({"xs": [{"a": 1}]}),
                "sort() supports",
            ),
            (
                json!({"xs": {"list": "int"}}),
                "xs.sum()",
                json!({"xs": [i64::MAX, 1]}),
                "overflow",
            ),
            (
                json!({"xs": "array"}),
                "xs.sum()",
                json!({"xs": [1, "two"]}),
                "sum() requires",
            ),
            (json!({}), "dyn(1).slice(0, 1)", json!({}), "expected list"),
            (
                json!({}),
                "[1].slice(dyn('a'), 1)",
                json!({}),
                "expected int start",
            ),
            (
                json!({}),
                "[1].slice(0, dyn('b'))",
                json!({}),
                "expected int end",
            ),
            (json!({}), "dyn(1).flatten()", json!({}), "expected list"),
            (json!({}), "dyn(1).distinct()", json!({}), "expected list"),
            (json!({}), "dyn(1).sort()", json!({}), "expected list"),
            (json!({}), "dyn(1).sum()", json!({}), "expected list"),
            (
                json!({}),
                "json.encode(b'bytes')",
                json!({}),
                "unsupported CEL value",
            ),
            (
                json!({}),
                "json.encode({1: 'a'})",
                json!({}),
                "map key must be a string",
            ),
        ];
        for (inputs_schema, expression, runtime_inputs, expected_error) in cases {
            let node = factory(json!({
                "language": "cel",
                "inputs": inputs_schema,
                "code": {"result": expression}
            }))
            .unwrap();
            let inputs: Inputs = runtime_inputs
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone().into()))
                .collect();
            let error = node
                .execution
                .as_task_node()
                .unwrap()
                .execute(inputs, &mut mf_runtime::ExecutionContext::default())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(expected_error),
                "{expression}: expected `{expected_error}`, got `{error}`"
            );
        }

        // Reject NaN in sort() and non-finite float in json.encode().
        for expression in ["[0.0 / 0.0, 1.0].sort()", "json.encode(1.0 / 0.0)"] {
            let node = factory(json!({
                "language": "cel",
                "inputs": {},
                "code": {"result": expression}
            }))
            .unwrap();
            assert!(
                node.execution
                    .as_task_node()
                    .unwrap()
                    .execute(Inputs::new(), &mut mf_runtime::ExecutionContext::default())
                    .is_err(),
                "{expression} should fail"
            );
        }

        // Reject values exceeding MAX_VALUE_DEPTH in json.encode().
        let mut max_depth_value = json!(1);
        for _ in 1..value::MAX_VALUE_DEPTH {
            max_depth_value = json!([max_depth_value]);
        }
        let deep_encode = factory(json!({
            "language": "cel",
            "inputs": {"item": "any"},
            "code": {"result": "json.encode([item])"}
        }))
        .unwrap();
        assert!(
            deep_encode
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("item".into(), max_depth_value.into())]),
                    &mut mf_runtime::ExecutionContext::default(),
                )
                .is_err(),
            "json.encode([item]) above MAX_VALUE_DEPTH should fail"
        );

        // Dynamic distinct preserves first-seen order for heterogeneous/object lists.
        let node = factory(json!({
            "language": "cel",
            "inputs": {"items": "array"},
            "code": {"result": "items.distinct()"}
        }))
        .unwrap();
        let result = node
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([(
                    "items".into(),
                    json!([{"a": 1}, {"b": 2}, {"a": 1}, 1]).into(),
                )]),
                &mut mf_runtime::ExecutionContext::default(),
            )
            .unwrap();
        assert_eq!(result.outputs["result"], json!([{"a": 1}, {"b": 2}, 1]));
    }

    #[test]
    fn documented_config_parses_in_a_workflow_definition() {
        mf_runtime::WorkflowDefinition::from_json(
            r#"{
                "version": "2026-09-26",
                "dependencies": {"code": {"package": "mfn-code", "version": "=0.1.0"}},
                "nodes": [{"id": "transform", "kind": "builtin.code", "config": {
                    "language": "cel",
                    "inputs": {"amount": "int"},
                    "code": {"doubled": "amount * 2"}
                }}],
                "outputs": [{"name": "result", "node": "transform", "port": "doubled"}]
            }"#,
        )
        .unwrap();
    }
}
