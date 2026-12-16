//! Lightweight JSON Schema validation for tool arguments and terminal payloads.

use regex::Regex;
use serde_json::{Map, Value};
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::collections::BTreeSet;

const MAX_DEPTH: usize = 64;
const MAX_ERRORS: usize = 16;

#[derive(Debug, Snafu)]
pub enum JsonSchemaError {
    #[snafu(display("invalid JSON Schema at `{path}`: {message}"))]
    InvalidSchema { path: String, message: String },
    #[snafu(display("invalid JSON Schema regex pattern at `{path}`: {source}"))]
    InvalidPattern { path: String, source: regex::Error },
}

/// Validates that `schema` is a structurally well-formed JSON Schema object.
pub fn validate_schema(schema: &Value) -> Result<(), JsonSchemaError> {
    let mut visited_refs = BTreeSet::new();
    validate_schema_node(schema, schema, "$", 0, &mut visited_refs)
}

/// Validates `value` against `schema`.
///
/// Returns `Ok(errors)` where an empty vector means `value` conforms to `schema`,
/// or `Err(JsonSchemaError)` if `schema` itself is malformed.
pub fn validate_instance(schema: &Value, value: &Value) -> Result<Vec<String>, JsonSchemaError> {
    validate_schema(schema)?;
    let mut errors = Vec::new();
    validate_value_node(schema, schema, value, "$", 0, &mut errors)?;
    Ok(errors)
}

/// Formats a list of validation errors into a concise, model-actionable message.
pub fn format_errors(errors: &[String]) -> String {
    if errors.is_empty() {
        return String::new();
    }
    if errors.len() <= MAX_ERRORS {
        return errors.join("; ");
    }
    let remaining = errors.len() - MAX_ERRORS;
    format!(
        "{}; ... and {remaining} more validation error{}",
        errors[..MAX_ERRORS].join("; "),
        if remaining == 1 { "" } else { "s" }
    )
}

fn validate_schema_node(
    root: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
    visited_refs: &mut BTreeSet<String>,
) -> Result<(), JsonSchemaError> {
    ensure!(
        depth <= MAX_DEPTH,
        InvalidSchemaSnafu {
            path,
            message: "schema nesting exceeds maximum depth",
        }
    );
    if schema.is_boolean() {
        return Ok(());
    }
    let obj = schema.as_object().context(InvalidSchemaSnafu {
        path,
        message: "schema must be a JSON object or boolean",
    })?;

    for defs_key in ["$defs", "definitions"] {
        if let Some(defs) = obj.get(defs_key) {
            let defs_obj = defs.as_object().context(InvalidSchemaSnafu {
                path: format!("{path}/{defs_key}"),
                message: "must be a JSON object",
            })?;
            for (name, sub) in defs_obj {
                validate_schema_node(
                    root,
                    sub,
                    &format!("{path}/{defs_key}/{name}"),
                    depth + 1,
                    visited_refs,
                )?;
            }
        }
    }

    if let Some(reference) = obj.get("$ref") {
        let target = reference.as_str().context(InvalidSchemaSnafu {
            path: format!("{path}/$ref"),
            message: "must be a string",
        })?;
        let resolved = resolve_local_ref(root, target, &format!("{path}/$ref"))?;
        if visited_refs.insert(target.to_owned()) {
            validate_schema_node(root, resolved, target, depth + 1, visited_refs)?;
            visited_refs.remove(target);
        }
    }

    if let Some(ty) = obj.get("type") {
        match ty {
            Value::String(name) => ensure!(
                is_valid_type_name(name),
                InvalidSchemaSnafu {
                    path: format!("{path}/type"),
                    message: format!("unsupported JSON Schema type `{name}`"),
                }
            ),
            Value::Array(items) => {
                ensure!(
                    !items.is_empty(),
                    InvalidSchemaSnafu {
                        path: format!("{path}/type"),
                        message: "type list must not be empty",
                    }
                );
                for (index, item) in items.iter().enumerate() {
                    let name = item.as_str().context(InvalidSchemaSnafu {
                        path: format!("{path}/type/{index}"),
                        message: "type entry must be a string",
                    })?;
                    ensure!(
                        is_valid_type_name(name),
                        InvalidSchemaSnafu {
                            path: format!("{path}/type/{index}"),
                            message: format!("unsupported JSON Schema type `{name}`"),
                        }
                    );
                }
            }
            _ => {
                return InvalidSchemaSnafu {
                    path: format!("{path}/type"),
                    message: "must be a type name string or non-empty array of type names",
                }
                .fail();
            }
        }
    }

    if let Some(nullable) = obj.get("nullable") {
        ensure!(
            nullable.is_boolean(),
            InvalidSchemaSnafu {
                path: format!("{path}/nullable"),
                message: "must be a boolean",
            }
        );
    }

    if let Some(enum_values) = obj.get("enum") {
        let list = enum_values.as_array().context(InvalidSchemaSnafu {
            path: format!("{path}/enum"),
            message: "must be a non-empty array",
        })?;
        ensure!(
            !list.is_empty(),
            InvalidSchemaSnafu {
                path: format!("{path}/enum"),
                message: "must be a non-empty array",
            }
        );
    }

    if let Some(properties) = obj.get("properties") {
        let props = properties.as_object().context(InvalidSchemaSnafu {
            path: format!("{path}/properties"),
            message: "must be a JSON object",
        })?;
        for (name, sub) in props {
            validate_schema_node(
                root,
                sub,
                &format!("{path}/properties/{name}"),
                depth + 1,
                visited_refs,
            )?;
        }
    }

    if let Some(required) = obj.get("required") {
        let list = required.as_array().context(InvalidSchemaSnafu {
            path: format!("{path}/required"),
            message: "must be an array of strings",
        })?;
        for (index, item) in list.iter().enumerate() {
            ensure!(
                item.is_string(),
                InvalidSchemaSnafu {
                    path: format!("{path}/required/{index}"),
                    message: "required property name must be a string",
                }
            );
        }
    }

    if let Some(additional) = obj.get("additionalProperties") {
        validate_schema_node(
            root,
            additional,
            &format!("{path}/additionalProperties"),
            depth + 1,
            visited_refs,
        )?;
    }

    if let Some(items) = obj.get("items") {
        validate_schema_node(
            root,
            items,
            &format!("{path}/items"),
            depth + 1,
            visited_refs,
        )?;
    }

    if let Some(unique) = obj.get("uniqueItems") {
        ensure!(
            unique.is_boolean(),
            InvalidSchemaSnafu {
                path: format!("{path}/uniqueItems"),
                message: "must be a boolean",
            }
        );
    }

    for count_key in [
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
    ] {
        if let Some(value) = obj.get(count_key) {
            ensure!(
                as_non_negative_usize(value).is_some(),
                InvalidSchemaSnafu {
                    path: format!("{path}/{count_key}"),
                    message: "must be a non-negative integer",
                }
            );
        }
    }

    for num_key in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if let Some(value) = obj.get(num_key) {
            ensure!(
                value.as_f64().is_some_and(f64::is_finite),
                InvalidSchemaSnafu {
                    path: format!("{path}/{num_key}"),
                    message: "must be a finite number",
                }
            );
        }
    }

    if let Some(multiple_of) = obj.get("multipleOf") {
        ensure!(
            multiple_of
                .as_f64()
                .is_some_and(|number| number.is_finite() && number > 0.0),
            InvalidSchemaSnafu {
                path: format!("{path}/multipleOf"),
                message: "must be a finite positive number",
            }
        );
    }

    if let Some(pattern) = obj.get("pattern") {
        let pattern = pattern.as_str().context(InvalidSchemaSnafu {
            path: format!("{path}/pattern"),
            message: "must be a string",
        })?;
        Regex::new(pattern).context(InvalidPatternSnafu {
            path: format!("{path}/pattern"),
        })?;
    }

    for combinator in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = obj.get(combinator) {
            let list = branches.as_array().context(InvalidSchemaSnafu {
                path: format!("{path}/{combinator}"),
                message: "must be a non-empty array of schemas",
            })?;
            ensure!(
                !list.is_empty(),
                InvalidSchemaSnafu {
                    path: format!("{path}/{combinator}"),
                    message: "must be a non-empty array of schemas",
                }
            );
            for (index, sub) in list.iter().enumerate() {
                validate_schema_node(
                    root,
                    sub,
                    &format!("{path}/{combinator}/{index}"),
                    depth + 1,
                    visited_refs,
                )?;
            }
        }
    }

    if let Some(not_schema) = obj.get("not") {
        validate_schema_node(
            root,
            not_schema,
            &format!("{path}/not"),
            depth + 1,
            visited_refs,
        )?;
    }

    Ok(())
}

fn validate_value_node(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) -> Result<(), JsonSchemaError> {
    if errors.len() > MAX_ERRORS {
        return Ok(());
    }
    ensure!(
        depth <= MAX_DEPTH,
        InvalidSchemaSnafu {
            path,
            message: "validation depth exceeds maximum limit",
        }
    );
    match schema {
        Value::Bool(true) => Ok(()),
        Value::Bool(false) => {
            errors.push(format!("{path}: value is disallowed by schema"));
            Ok(())
        }
        Value::Object(obj) => {
            validate_object_schema(root, obj, value, path, depth, errors)?;
            Ok(())
        }
        _ => InvalidSchemaSnafu {
            path,
            message: "schema must be a JSON object or boolean",
        }
        .fail(),
    }
}

fn validate_object_schema(
    root: &Value,
    obj: &Map<String, Value>,
    value: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) -> Result<(), JsonSchemaError> {
    if let Some(target) = obj.get("$ref").and_then(Value::as_str) {
        let resolved = resolve_local_ref(root, target, path)?;
        validate_value_node(root, resolved, value, path, depth + 1, errors)?;
    }

    let nullable = obj
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if nullable && value.is_null() {
        return Ok(());
    }

    if let Some(expected_const) = obj.get("const")
        && !json_equals(value, expected_const)
    {
        errors.push(format!("{path}: must equal {expected_const}"));
    }

    if let Some(enum_values) = obj.get("enum").and_then(Value::as_array)
        && !enum_values
            .iter()
            .any(|candidate| json_equals(value, candidate))
    {
        let allowed = enum_values
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(format!("{path}: must be one of [{allowed}]"));
    }

    if let Some(type_spec) = obj.get("type") {
        let matches = match type_spec {
            Value::String(name) => matches_type(value, name),
            Value::Array(names) => names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| matches_type(value, name)),
            _ => true,
        };
        if !matches {
            let expected = match type_spec {
                Value::String(name) => name.clone(),
                Value::Array(names) => names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" or "),
                _ => "valid type".into(),
            };
            errors.push(format!(
                "{path}: expected {expected}, got {}",
                json_type_name(value)
            ));
        }
    }

    match value {
        Value::String(text) => validate_string(obj, text, path, errors)?,
        Value::Number(number) => validate_number(obj, number, path, errors),
        Value::Array(items) => validate_array(root, obj, items, path, depth, errors)?,
        Value::Object(map) => validate_object(root, obj, map, path, depth, errors)?,
        Value::Null | Value::Bool(_) => {}
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_value_node(root, sub, value, path, depth + 1, errors)?;
        }
    }

    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let mut matched = false;
        for sub in any_of {
            let mut branch_errors = Vec::new();
            validate_value_node(root, sub, value, path, depth + 1, &mut branch_errors)?;
            if branch_errors.is_empty() {
                matched = true;
                break;
            }
        }
        if !matched {
            errors.push(format!(
                "{path}: value did not match any allowed schema in anyOf"
            ));
        }
    }

    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let mut match_count = 0usize;
        for sub in one_of {
            let mut branch_errors = Vec::new();
            validate_value_node(root, sub, value, path, depth + 1, &mut branch_errors)?;
            if branch_errors.is_empty() {
                match_count += 1;
            }
        }
        if match_count != 1 {
            errors.push(format!(
                "{path}: value must match exactly one schema in oneOf (matched {match_count})"
            ));
        }
    }

    if let Some(not_schema) = obj.get("not") {
        let mut branch_errors = Vec::new();
        validate_value_node(root, not_schema, value, path, depth + 1, &mut branch_errors)?;
        if branch_errors.is_empty() {
            errors.push(format!("{path}: value must not match the `not` schema"));
        }
    }

    Ok(())
}

fn validate_string(
    obj: &Map<String, Value>,
    text: &str,
    path: &str,
    errors: &mut Vec<String>,
) -> Result<(), JsonSchemaError> {
    let char_len = text.chars().count();
    if let Some(min_length) = obj.get("minLength").and_then(as_non_negative_usize)
        && char_len < min_length
    {
        errors.push(format!(
            "{path}: string length {char_len} is less than minLength {min_length}"
        ));
    }
    if let Some(max_length) = obj.get("maxLength").and_then(as_non_negative_usize)
        && char_len > max_length
    {
        errors.push(format!(
            "{path}: string length {char_len} exceeds maxLength {max_length}"
        ));
    }
    if let Some(pattern) = obj.get("pattern").and_then(Value::as_str) {
        let regex = Regex::new(pattern).context(InvalidPatternSnafu {
            path: format!("{path}/pattern"),
        })?;
        if !regex.is_match(text) {
            errors.push(format!("{path}: string does not match pattern `{pattern}`"));
        }
    }
    Ok(())
}

fn validate_number(
    obj: &Map<String, Value>,
    number: &serde_json::Number,
    path: &str,
    errors: &mut Vec<String>,
) {
    let Some(value) = number.as_f64() else {
        return;
    };
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
        && value < min
    {
        errors.push(format!("{path}: value {number} is less than minimum {min}"));
    }
    if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
        && value > max
    {
        errors.push(format!("{path}: value {number} exceeds maximum {max}"));
    }
    if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64)
        && value <= ex_min
    {
        errors.push(format!(
            "{path}: value {number} must be greater than {ex_min}"
        ));
    }
    if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64)
        && value >= ex_max
    {
        errors.push(format!("{path}: value {number} must be less than {ex_max}"));
    }
    if let Some(divisor) = obj.get("multipleOf").and_then(Value::as_f64) {
        let quotient = value / divisor;
        let distance = (quotient - quotient.round()).abs();
        if !quotient.is_finite() || distance > 1e-9 * quotient.abs().max(1.0) {
            errors.push(format!(
                "{path}: value {number} is not a multiple of {divisor}"
            ));
        }
    }
}

fn validate_array(
    root: &Value,
    obj: &Map<String, Value>,
    items: &[Value],
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) -> Result<(), JsonSchemaError> {
    if let Some(min_items) = obj.get("minItems").and_then(as_non_negative_usize)
        && items.len() < min_items
    {
        errors.push(format!(
            "{path}: array length {} is less than minItems {min_items}",
            items.len()
        ));
    }
    if let Some(max_items) = obj.get("maxItems").and_then(as_non_negative_usize)
        && items.len() > max_items
    {
        errors.push(format!(
            "{path}: array length {} exceeds maxItems {max_items}",
            items.len()
        ));
    }
    if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
        'outer: for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                if json_equals(&items[i], &items[j]) {
                    errors.push(format!("{path}: array items must be unique"));
                    break 'outer;
                }
            }
        }
    }
    if let Some(item_schema) = obj.get("items") {
        for (index, item) in items.iter().enumerate() {
            let child_path = child_pointer(path, &index.to_string());
            validate_value_node(root, item_schema, item, &child_path, depth + 1, errors)?;
            if errors.len() > MAX_ERRORS {
                break;
            }
        }
    }
    Ok(())
}

fn validate_object(
    root: &Value,
    obj: &Map<String, Value>,
    map: &Map<String, Value>,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) -> Result<(), JsonSchemaError> {
    if let Some(min_props) = obj.get("minProperties").and_then(as_non_negative_usize)
        && map.len() < min_props
    {
        errors.push(format!(
            "{path}: object has {} properties, fewer than minProperties {min_props}",
            map.len()
        ));
    }
    if let Some(max_props) = obj.get("maxProperties").and_then(as_non_negative_usize)
        && map.len() > max_props
    {
        errors.push(format!(
            "{path}: object has {} properties, more than maxProperties {max_props}",
            map.len()
        ));
    }
    if let Some(required) = obj.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(key) {
                errors.push(format!(
                    "{}: missing required property `{key}`",
                    child_pointer(path, key)
                ));
            }
        }
    }
    let properties = obj.get("properties").and_then(Value::as_object);
    let additional = obj.get("additionalProperties");
    for (key, child_value) in map {
        let child_path = child_pointer(path, key);
        if let Some(prop_schema) = properties.and_then(|props| props.get(key)) {
            validate_value_node(
                root,
                prop_schema,
                child_value,
                &child_path,
                depth + 1,
                errors,
            )?;
        } else if let Some(additional_schema) = additional {
            match additional_schema {
                Value::Bool(true) => {}
                Value::Bool(false) => {
                    errors.push(format!(
                        "{child_path}: additional property `{key}` is not allowed"
                    ));
                }
                schema => {
                    validate_value_node(root, schema, child_value, &child_path, depth + 1, errors)?;
                }
            }
        }
        if errors.len() > MAX_ERRORS {
            break;
        }
    }
    Ok(())
}

fn resolve_local_ref<'a>(
    root: &'a Value,
    reference: &str,
    path: &str,
) -> Result<&'a Value, JsonSchemaError> {
    if reference == "#" {
        return Ok(root);
    }
    let pointer = reference.strip_prefix('#').context(InvalidSchemaSnafu {
        path,
        message: format!("only local JSON Pointer `$ref` is supported, got `{reference}`"),
    })?;
    ensure!(
        pointer.starts_with('/'),
        InvalidSchemaSnafu {
            path,
            message: format!("invalid local `$ref` `{reference}`"),
        }
    );
    root.pointer(pointer).context(InvalidSchemaSnafu {
        path,
        message: format!("unresolved `$ref` `{reference}`"),
    })
}

fn is_valid_type_name(name: &str) -> bool {
    matches!(
        name,
        "null" | "boolean" | "integer" | "number" | "string" | "array" | "object"
    )
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => is_json_integer(value),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn is_json_integer(value: &Value) -> bool {
    let Some(number) = value.as_number() else {
        return false;
    };
    if number.is_i64() || number.is_u64() {
        return true;
    }
    number
        .as_f64()
        .is_some_and(|float| float.is_finite() && float.fract() == 0.0)
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) if is_json_integer(value) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn as_non_negative_usize(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|number| usize::try_from(number).ok())
}

fn json_equals(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
            (Some(x), Some(y)) => x == y,
            _ => match (a.as_u64(), b.as_u64()) {
                (Some(x), Some(y)) => x == y,
                _ => a.as_f64() == b.as_f64(),
            },
        },
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_equals(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| json_equals(v, other)))
        }
        _ => left == right,
    }
}

fn child_pointer(parent: &str, segment: &str) -> String {
    let escaped = segment.replace('~', "~0").replace('/', "~1");
    if parent == "$" {
        format!("/{escaped}")
    } else {
        format!("{parent}/{escaped}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_objects_types_required_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": 10},
                "age": {"type": "integer", "minimum": 0, "maximum": 120},
                "score": {"type": "number", "exclusiveMinimum": 0.0, "exclusiveMaximum": 1.0},
                "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1, "uniqueItems": true},
                "status": {"enum": ["ok", "error"]},
                "version": {"const": 1}
            },
            "required": ["name", "age"],
            "additionalProperties": false
        });

        assert!(
            validate_instance(
                &schema,
                &json!({
                    "name": "Ada",
                    "age": 36,
                    "score": 0.75,
                    "tags": ["a", "b"],
                    "status": "ok",
                    "version": 1
                })
            )
            .unwrap()
            .is_empty()
        );

        // Float with zero fractional part is a valid JSON Schema integer.
        assert!(
            validate_instance(&schema, &json!({"name": "Ada", "age": 36.0}))
                .unwrap()
                .is_empty()
        );

        let errors = validate_instance(
            &schema,
            &json!({
                "name": "A",
                "age": 36.5,
                "score": 1.0,
                "tags": ["x", "x"],
                "status": "pending",
                "version": 2,
                "extra": true
            }),
        )
        .unwrap();
        let formatted = format_errors(&errors);
        assert!(formatted.contains("/name"), "{formatted}");
        assert!(formatted.contains("/age"), "{formatted}");
        assert!(formatted.contains("/score"), "{formatted}");
        assert!(formatted.contains("/tags"), "{formatted}");
        assert!(formatted.contains("/status"), "{formatted}");
        assert!(formatted.contains("/version"), "{formatted}");
        assert!(formatted.contains("/extra"), "{formatted}");
    }

    #[test]
    fn validates_combinators_nullable_pattern_and_local_refs() {
        let schema = json!({
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "pattern": "^[a-z]+-[0-9]+$"},
                        "child": {"anyOf": [{"$ref": "#/$defs/node"}, {"type": "null"}]}
                    },
                    "required": ["id"],
                    "additionalProperties": false
                }
            },
            "$ref": "#/$defs/node"
        });

        assert!(
            validate_instance(
                &schema,
                &json!({"id": "root-1", "child": {"id": "leaf-2", "child": null}})
            )
            .unwrap()
            .is_empty()
        );

        let errors =
            validate_instance(&schema, &json!({"id": "BAD", "child": {"id": "leaf-2"}})).unwrap();
        assert!(format_errors(&errors).contains("/id"), "{errors:?}");

        let nullable = json!({"type": "string", "nullable": true});
        assert!(
            validate_instance(&nullable, &json!(null))
                .unwrap()
                .is_empty()
        );
        assert!(
            validate_instance(&nullable, &json!("ok"))
                .unwrap()
                .is_empty()
        );
        assert!(!validate_instance(&nullable, &json!(42)).unwrap().is_empty());

        let one_of = json!({
            "oneOf": [
                {"type": "integer", "multipleOf": 2},
                {"type": "integer", "multipleOf": 3}
            ]
        });
        assert!(validate_instance(&one_of, &json!(4)).unwrap().is_empty());
        assert!(!validate_instance(&one_of, &json!(6)).unwrap().is_empty());

        let not_zero = json!({"type": "integer", "not": {"const": 0}});
        assert!(validate_instance(&not_zero, &json!(1)).unwrap().is_empty());
        assert!(!validate_instance(&not_zero, &json!(0)).unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_schemas_upfront() {
        let mut deeply_nested = json!({"type": "string"});
        for _ in 0..=MAX_DEPTH {
            deeply_nested = json!({"type": "array", "items": deeply_nested});
        }
        for invalid in [
            json!(123),
            json!({"$defs": []}),
            json!({"$ref": 42}),
            json!({"$ref": "#not-a-pointer"}),
            json!({"$ref": "https://example.invalid/schema.json"}),
            json!({"$ref": "#/$defs/missing"}),
            json!({"type": "bogus"}),
            json!({"type": []}),
            json!({"type": [1]}),
            json!({"type": ["bogus"]}),
            json!({"type": 42}),
            json!({"nullable": "yes"}),
            json!({"enum": "not-array"}),
            json!({"enum": []}),
            json!({"properties": []}),
            json!({"required": "name"}),
            json!({"required": [1]}),
            json!({"uniqueItems": "yes"}),
            json!({"minLength": -1}),
            json!({"minimum": "zero"}),
            json!({"multipleOf": 0}),
            json!({"pattern": 123}),
            json!({"pattern": "[unclosed"}),
            json!({"anyOf": "bad"}),
            json!({"anyOf": []}),
            json!({"not": 123}),
            deeply_nested,
        ] {
            assert!(validate_schema(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn covers_boolean_schemas_bounds_allof_type_unions_and_error_truncation() {
        assert!(
            validate_instance(&json!(true), &json!("anything"))
                .unwrap()
                .is_empty()
        );
        assert!(
            !validate_instance(&json!(false), &json!("anything"))
                .unwrap()
                .is_empty()
        );

        let union = json!({
            "type": ["string", "null"],
            "maxLength": 3
        });
        assert!(validate_instance(&union, &json!(null)).unwrap().is_empty());
        assert!(validate_instance(&union, &json!("ok")).unwrap().is_empty());
        assert!(
            format_errors(&validate_instance(&union, &json!("toolong")).unwrap())
                .contains("maxLength")
        );
        assert!(
            format_errors(&validate_instance(&union, &json!(true)).unwrap())
                .contains("string or null")
        );

        let bounds = json!({
            "type": "object",
            "minProperties": 1,
            "maxProperties": 2,
            "properties": {
                "a/b~c": {"type": "number", "minimum": 1, "maximum": 10, "exclusiveMinimum": 0, "exclusiveMaximum": 11, "multipleOf": 2},
                "list": {"type": "array", "minItems": 1, "maxItems": 2, "items": {"type": "boolean"}}
            },
            "additionalProperties": {"type": "string"},
            "allOf": [{"required": ["a/b~c"]}]
        });
        assert!(
            validate_instance(&bounds, &json!({"a/b~c": 4, "list": [true]}))
                .unwrap()
                .is_empty()
        );
        let errs = validate_instance(&bounds, &json!({})).unwrap();
        let text = format_errors(&errs);
        assert!(text.contains("minProperties"), "{text}");
        assert!(text.contains("/a~1b~0c"), "{text}");

        let errs = validate_instance(
            &bounds,
            &json!({"a/b~c": 12, "list": [true, false, true], "extra": 99}),
        )
        .unwrap();
        let text = format_errors(&errs);
        assert!(text.contains("maxProperties"), "{text}");
        assert!(text.contains("maximum"), "{text}");
        assert!(text.contains("maxItems"), "{text}");
        assert!(text.contains("/extra"), "{text}");

        let errs = validate_instance(&bounds, &json!({"a/b~c": 3, "list": []})).unwrap();
        let text = format_errors(&errs);
        assert!(text.contains("multiple of"), "{text}");
        assert!(text.contains("minItems"), "{text}");

        let ex_min = json!({"type": "number", "exclusiveMinimum": 5});
        assert!(
            format_errors(&validate_instance(&ex_min, &json!(5)).unwrap()).contains("greater than")
        );
        let any_of = json!({"anyOf": [{"type": "string"}, {"type": "boolean"}]});
        assert!(format_errors(&validate_instance(&any_of, &json!(42)).unwrap()).contains("anyOf"));

        // Local root `$ref` (`#`) and structured equality in `enum`.
        let root_ref = json!({
            "type": "object",
            "properties": {"self": {"$ref": "#"}},
            "additionalProperties": false
        });
        assert!(
            validate_instance(&root_ref, &json!({"self": {}}))
                .unwrap()
                .is_empty()
        );

        let enum_complex = json!({"enum": [{"k": [1, 2]}, [3.0, 4.0]]});
        assert!(
            validate_instance(&enum_complex, &json!({"k": [1, 2]}))
                .unwrap()
                .is_empty()
        );
        assert!(
            validate_instance(&enum_complex, &json!([3.0, 4.0]))
                .unwrap()
                .is_empty()
        );

        // Truncate formatting above MAX_ERRORS.
        let many: Vec<String> = (0..=(MAX_ERRORS + 2))
            .map(|i| format!("/item/{i}: invalid"))
            .collect();
        let truncated = format_errors(&many);
        assert!(truncated.contains("more validation errors"), "{truncated}");
        assert_eq!(format_errors(&[]), "");
    }
}
