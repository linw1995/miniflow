//! JSON Schema validation backed by `jsonschema` (offline, no network or filesystem resolution).

use serde_json::Value;
use snafu::{ResultExt, Snafu};

const MAX_ERRORS: usize = 16;

#[derive(Debug, Snafu)]
pub enum JsonSchemaError {
    #[snafu(display("invalid JSON Schema: {source}"))]
    Meta {
        #[snafu(source(from(jsonschema::ValidationError<'static>, Box::new)))]
        source: Box<jsonschema::ValidationError<'static>>,
    },
    #[snafu(display("invalid JSON Schema: {source}"))]
    Compile {
        #[snafu(source(from(jsonschema::ValidationError<'static>, Box::new)))]
        source: Box<jsonschema::ValidationError<'static>>,
    },
}

fn compile_validator(schema: &Value) -> Result<jsonschema::Validator, JsonSchemaError> {
    jsonschema::meta::validate(schema)
        .map_err(|error| error.to_owned())
        .context(MetaSnafu)?;
    jsonschema::options().build(schema).context(CompileSnafu)
}

/// Validates that `schema` is a well-formed JSON Schema and can be compiled offline.
pub fn validate_schema(schema: &Value) -> Result<(), JsonSchemaError> {
    compile_validator(schema)?;
    Ok(())
}

/// Validates `value` against `schema`.
///
/// Returns `Ok(errors)` where an empty vector means `value` conforms to `schema`,
/// or `Err(JsonSchemaError)` if `schema` itself is malformed.
pub fn validate_instance(schema: &Value, value: &Value) -> Result<Vec<String>, JsonSchemaError> {
    let validator = compile_validator(schema)?;
    let errors = validator
        .iter_errors(value)
        .take(MAX_ERRORS + 1)
        .map(|error| {
            let path = error.instance_path().as_str();
            let pointer = if path.is_empty() { "$" } else { path };
            format!("{pointer}: {error}")
        })
        .collect();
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_objects_types_bounds_combinators_and_local_refs() {
        let schema = json!({
            "$defs": {
                "tag": {"type": "string", "pattern": "^[a-z]+-[0-9]+$"}
            },
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": 10},
                "age": {"type": "integer", "minimum": 0, "maximum": 120},
                "score": {"type": "number", "exclusiveMinimum": 0.0, "exclusiveMaximum": 1.0},
                "tags": {"type": "array", "items": {"$ref": "#/$defs/tag"}, "minItems": 1, "uniqueItems": true},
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
                    "tags": ["a-1", "b-2"],
                    "status": "ok",
                    "version": 1
                })
            )
            .unwrap()
            .is_empty()
        );

        let errors = validate_instance(
            &schema,
            &json!({
                "name": "A",
                "age": 36.5,
                "score": 1.0,
                "tags": ["BAD", "BAD"],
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
        assert!(formatted.contains("extra"), "{formatted}");
    }

    #[test]
    fn rejects_malformed_schemas_and_truncates_error_lists() {
        for invalid in [
            json!(123),
            json!({"type": "bogus"}),
            json!({"type": []}),
            json!({"required": "name"}),
            json!({"pattern": "[unclosed"}),
            json!({"minLength": -1}),
            json!({"$ref": "#/$defs/missing"}),
            json!({"anyOf": []}),
            json!({"enum": "not-an-array"}),
        ] {
            assert!(validate_schema(&invalid).is_err(), "{invalid}");
        }

        let many: Vec<String> = (0..=(MAX_ERRORS + 2))
            .map(|i| format!("/item/{i}: invalid"))
            .collect();
        assert!(format_errors(&many).contains("more validation errors"));
        assert_eq!(format_errors(&[]), "");
    }
}
