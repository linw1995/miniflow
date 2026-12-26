//! Opt-in Streamable HTTP MCP client nodes powered by `rmcp`.

mod call_tool;
mod client;
mod list_tools;
#[cfg(feature = "test-support")]
#[path = "../tests/support/mod.rs"]
pub mod test_support;
mod transport;

pub use call_tool::{
    CALL_TOOL_KIND, CallToolEmission, CallToolInputs, CallToolOutputs, prepare_call_tool,
};
pub use list_tools::{
    LIST_TOOLS_KIND, ListToolsInputs, ListToolsOutputs, McpToolDefinition, McpToolInfo,
    McpToolRoute, prepare_list_tools,
};

use mf_runtime::{
    ConfigTemplate, ContextReference, ExecutionContext, FutureExecutionError, Inputs,
    NodeBuildError, NodeExecutionError, Shared, ValueRef, deserialize_config,
};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;
use snafu::{IntoError, OptionExt, ResultExt, Snafu, ensure};
use std::{collections::BTreeMap, error::Error, fmt, sync::Arc};

pub const LIST_TOOLS_STARTED_EVENT: &str = "mcp.list_tools.started";
pub const LIST_TOOLS_FINISHED_EVENT: &str = "mcp.list_tools.finished";
pub const CALL_TOOL_STARTED_EVENT: &str = "mcp.call_tool.started";
pub const CALL_TOOL_FINISHED_EVENT: &str = "mcp.call_tool.finished";

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "authorization",
    "content-length",
    "content-type",
    "host",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-session-id",
];

#[derive(mf_runtime::NodeInputs)]
struct Config {
    endpoint: String,
    token: Option<Shared<String>>,
    token_env: Option<String>,
    headers: Option<BTreeMap<String, Shared<String>>>,
    timeout_ms: u64,
    capture_errors: bool,
}

#[derive(Debug, Snafu)]
pub enum McpConfigError {
    #[snafu(display("configuration `{field}` requires {requirement}"))]
    InvalidConfig {
        field: String,
        requirement: &'static str,
    },
    #[snafu(display("configuration `endpoint` is not a valid absolute URL: {source}"))]
    EndpointUrl { source: url::ParseError },
    #[snafu(display("invalid MCP configuration: {source}"))]
    Decode {
        source: mf_runtime::InputDecodeError,
    },
    #[snafu(display("configuration `{field}`: {source}"))]
    Template {
        field: String,
        source: mf_runtime::ConfigTemplateError,
    },
    #[snafu(display("configuration `{field}` is not a valid HTTP header name: {source}"))]
    InvalidHeaderName {
        field: String,
        source: reqwest::header::InvalidHeaderName,
    },
    #[snafu(display("configuration `{field}` is not a valid HTTP header value: {source}"))]
    InvalidHeaderValue {
        field: String,
        source: reqwest::header::InvalidHeaderValue,
    },
    #[snafu(display("configuration `{field}` has an incompatible type: {source}"))]
    ConfigType {
        field: String,
        source: mf_runtime::TypeMismatch,
    },
}

impl From<McpConfigError> for NodeBuildError {
    fn from(source: McpConfigError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

enum HeaderTemplates {
    Dynamic(ConfigTemplate),
    Entries(BTreeMap<String, ConfigTemplate>),
}

struct PreparedConfig {
    fields: BTreeMap<String, ConfigTemplate>,
    headers: Option<HeaderTemplates>,
}

impl PreparedConfig {
    fn parse(value: Value) -> Result<Self, NodeBuildError> {
        let mut fields: BTreeMap<String, Value> = deserialize_config(value)?;
        ensure!(
            fields.contains_key("endpoint"),
            InvalidConfigSnafu {
                field: "endpoint",
                requirement: "an absolute HTTP or HTTPS MCP endpoint URL",
            }
        );
        ensure!(
            !(fields.contains_key("token") && fields.contains_key("token_env")),
            InvalidConfigSnafu {
                field: "token",
                requirement: "at most one credential source (`token` or `token_env`)",
            }
        );
        for (name, default) in [
            ("timeout_ms", Value::from(DEFAULT_TIMEOUT_MS)),
            ("capture_errors", Value::from(false)),
        ] {
            fields.entry(name.into()).or_insert(default);
        }

        let headers = match fields.remove("headers") {
            Some(raw) => Some(parse_headers_config(raw)?),
            None => None,
        };

        let ports = <Config as mf_runtime::NodeInputs>::ports();
        let mut templates = BTreeMap::new();
        for (field, value) in fields {
            let port =
                ports
                    .iter()
                    .find(|port| port.name == field)
                    .context(InvalidConfigSnafu {
                        field: &field,
                        requirement: "a supported MCP configuration field",
                    })?;
            let template = ConfigTemplate::parse(value).context(TemplateSnafu { field: &field })?;
            if field == "token" {
                ensure!(
                    !template.references(&field).is_empty(),
                    InvalidConfigSnafu {
                        field: &field,
                        requirement: "a runtime template instead of a literal credential",
                    }
                );
            }
            if field == "token_env" {
                ensure!(
                    template.literal().is_some(),
                    InvalidConfigSnafu {
                        field: &field,
                        requirement: "a literal environment-variable name",
                    }
                );
            }
            if let Some(value) = template.literal() {
                port.value_type
                    .validate_shared(value)
                    .context(ConfigTypeSnafu { field: &field })?;
                validate_field(&field, value)?;
            }
            templates.insert(field, template);
        }

        Ok(Self {
            fields: templates,
            headers,
        })
    }

    fn references(&self) -> Vec<ContextReference> {
        let mut refs: Vec<ContextReference> = self
            .fields
            .iter()
            .flat_map(|(field, template)| template.references(field))
            .collect();
        match &self.headers {
            Some(HeaderTemplates::Dynamic(template)) => refs.extend(template.references("headers")),
            Some(HeaderTemplates::Entries(entries)) => {
                for (name, template) in entries {
                    refs.extend(template.references(&format!("headers.{name}")));
                }
            }
            None => {}
        }
        refs
    }

    fn resolve(&self, context: &ExecutionContext) -> Result<ResolvedConfig, McpConfigError> {
        let mut fields = Inputs::new();
        for (field, template) in &self.fields {
            let value = template.resolve(context).context(TemplateSnafu { field })?;
            let value = if field == "token" {
                value.into_secret()
            } else {
                value
            };
            fields.insert(field.clone(), value);
        }
        if let Some(headers) = &self.headers {
            let resolved_headers = match headers {
                HeaderTemplates::Dynamic(template) => template
                    .resolve(context)
                    .context(TemplateSnafu { field: "headers" })?,
                HeaderTemplates::Entries(entries) => {
                    let mut map = Vec::with_capacity(entries.len());
                    for (name, template) in entries {
                        let value = template.resolve(context).context(TemplateSnafu {
                            field: format!("headers.{name}"),
                        })?;
                        map.push((Arc::<str>::from(name.as_str()), value));
                    }
                    ValueRef::object(map)
                }
            };
            fields.insert("headers".into(), resolved_headers);
        }

        let config =
            <Config as mf_runtime::NodeInputs>::from_inputs(fields.clone()).context(DecodeSnafu)?;
        for (field, value) in &fields {
            if field != "headers" {
                validate_field(field, value)?;
            }
        }
        let endpoint = validate_endpoint(&config.endpoint)?;
        let mut headers = Vec::new();
        if let Some(raw_headers) = config.headers {
            for (name, value) in raw_headers {
                let header_name = validate_header_name(&name)?;
                let raw_val = value.value().as_str().expect("validated header string");
                let header_value = validate_header_value(&name, raw_val)?;
                headers.push((header_name, header_value));
            }
        }

        Ok(ResolvedConfig {
            endpoint,
            token: config.token,
            token_env: config.token_env,
            headers,
            timeout_ms: config.timeout_ms,
            capture_errors: config.capture_errors,
        })
    }
}

struct ResolvedConfig {
    endpoint: String,
    token: Option<Shared<String>>,
    token_env: Option<String>,
    headers: Vec<(HeaderName, HeaderValue)>,
    timeout_ms: u64,
    capture_errors: bool,
}

impl ResolvedConfig {
    fn resolve_token(&self) -> Result<Option<String>, McpExecutionError> {
        if let Some(token) = &self.token {
            let value = token
                .value()
                .as_str()
                .expect("validated credential")
                .trim()
                .to_owned();
            return Ok((!value.is_empty()).then_some(value));
        }
        if let Some(var) = &self.token_env {
            let value = std::env::var(var).context(CredentialsSnafu {
                variable: var.clone(),
            })?;
            let trimmed = value.trim().to_owned();
            ensure!(
                !trimmed.is_empty(),
                EmptyCredentialsSnafu {
                    variable: var.clone(),
                }
            );
            return Ok(Some(trimmed));
        }
        Ok(None)
    }
}

fn parse_headers_config(raw: Value) -> Result<HeaderTemplates, McpConfigError> {
    if let Some(object) = raw.as_object()
        && !object.contains_key("$ref")
        && !object.contains_key("$template")
    {
        let mut entries = BTreeMap::new();
        for (name, value) in object {
            validate_header_name(name)?;
            let field = format!("headers.{name}");
            let template = ConfigTemplate::parse(value.clone()).context(TemplateSnafu {
                field: field.clone(),
            })?;
            if let Some(literal) = template.literal() {
                let text = literal.as_str().context(InvalidConfigSnafu {
                    field: field.clone(),
                    requirement: "a string header value",
                })?;
                validate_header_value(name, text)?;
            }
            entries.insert(name.clone(), template);
        }
        return Ok(HeaderTemplates::Entries(entries));
    }
    let template = ConfigTemplate::parse(raw).context(TemplateSnafu { field: "headers" })?;
    if let Some(literal) = template.literal() {
        ensure!(
            literal.is_object(),
            InvalidConfigSnafu {
                field: "headers",
                requirement: "an object mapping header names to strings",
            }
        );
    }
    Ok(HeaderTemplates::Dynamic(template))
}

fn validate_endpoint(raw: &str) -> Result<String, McpConfigError> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "a nonblank HTTP or HTTPS URL",
        }
    );
    let url = url::Url::parse(trimmed).context(EndpointUrlSnafu)?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "an absolute HTTP or HTTPS URL",
        }
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "no embedded credentials or fragment",
        }
    );
    Ok(url.into())
}

fn validate_header_name(name: &str) -> Result<HeaderName, McpConfigError> {
    let parsed =
        HeaderName::from_bytes(name.as_bytes()).with_context(|_| InvalidHeaderNameSnafu {
            field: format!("headers.{name}"),
        })?;
    ensure!(
        !RESERVED_HEADERS
            .iter()
            .any(|reserved| parsed.as_str().eq_ignore_ascii_case(reserved)),
        InvalidConfigSnafu {
            field: format!("headers.{name}"),
            requirement: "a non-reserved HTTP header name (use `token` or `token_env` for Authorization)",
        }
    );
    Ok(parsed)
}

fn validate_header_value(name: &str, value: &str) -> Result<HeaderValue, McpConfigError> {
    HeaderValue::from_str(value).with_context(|_| InvalidHeaderValueSnafu {
        field: format!("headers.{name}"),
    })
}

fn validate_field(field: &str, value: &ValueRef) -> Result<(), McpConfigError> {
    let requirement = match field {
        "token_env"
            if value.as_str().unwrap().trim().is_empty()
                || value.as_str().unwrap().contains(['=', '\0']) =>
        {
            Some("a nonblank valid environment-variable name")
        }
        "timeout_ms" if value.as_u64() == Some(0) => Some("a positive integer"),
        "endpoint" => {
            validate_endpoint(value.as_str().unwrap())?;
            None
        }
        _ => None,
    };
    if let Some(requirement) = requirement {
        return InvalidConfigSnafu { field, requirement }.fail();
    }
    Ok(())
}

fn sanitize_endpoint_for_telemetry(endpoint: &str) -> String {
    match url::Url::parse(endpoint) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        Err(_) => "<invalid>".into(),
    }
}

/// Validates literals and template syntax without resolving runtime values or performing I/O.
pub fn validate_config(value: Value) -> Result<(), NodeBuildError> {
    PreparedConfig::parse(value).map(|_| ())
}

#[derive(Snafu)]
pub enum McpExecutionError {
    #[snafu(transparent)]
    Configuration { source: McpConfigError },
    #[snafu(display("MCP input `{path}` requires {requirement}"))]
    InvalidInput {
        path: String,
        requirement: &'static str,
    },
    #[snafu(display("could not read MCP credential variable `{variable}`"))]
    Credentials {
        variable: String,
        source: std::env::VarError,
    },
    #[snafu(display("MCP credential variable `{variable}` is empty"))]
    EmptyCredentials { variable: String },
    #[snafu(display("could not initialize the MCP HTTP client"))]
    ClientInitialization { source: Arc<reqwest::Error> },
    #[snafu(display("could not initialize the MCP Tokio reactor"))]
    RuntimeInitialization { source: Arc<std::io::Error> },
    #[snafu(display("MCP {operation} initialization failed: {source}"))]
    Initialize {
        operation: &'static str,
        #[snafu(source(from(rmcp::service::ClientInitializeError, Box::new)))]
        source: Box<rmcp::service::ClientInitializeError>,
    },
    #[snafu(display("MCP {operation} failed: {source}"))]
    ServiceCall {
        operation: &'static str,
        #[snafu(source(from(rmcp::ServiceError, Box::new)))]
        source: Box<rmcp::ServiceError>,
    },
    #[snafu(display("MCP {operation} response requires {requirement}"))]
    InvalidResponse {
        operation: &'static str,
        requirement: &'static str,
    },
    #[snafu(display("MCP server reported duplicate tool `{name}`"))]
    DuplicateToolName { name: String },
    #[snafu(display(
        "MCP exported tool name `{exported}` collides between `{first}` and `{second}`"
    ))]
    ExportedNameCollision {
        exported: String,
        first: String,
        second: String,
    },
    #[snafu(display("could not encode MCP {operation} payload: {source}"))]
    EncodePayload {
        operation: &'static str,
        source: serde_json::Error,
    },
    #[snafu(display("could not publish MCP progress output: {source}"))]
    Publication { source: NodeExecutionError },
    #[snafu(display("MCP {operation} timed out after {timeout_ms} ms"))]
    RequestTimeout {
        operation: &'static str,
        timeout_ms: u64,
        source: FutureExecutionError,
    },
    #[snafu(display("MCP timeout exceeds the monotonic clock range"))]
    DeadlineRange,
    #[snafu(transparent)]
    Future { source: FutureExecutionError },
}

impl fmt::Debug for McpExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpExecutionError")
            .field("message", &format_args!("{self}"))
            .finish()
    }
}

impl From<McpExecutionError> for NodeExecutionError {
    fn from(source: McpExecutionError) -> Self {
        let business = matches!(
            source,
            McpExecutionError::InvalidInput { .. }
                | McpExecutionError::Initialize { .. }
                | McpExecutionError::ServiceCall { .. }
                | McpExecutionError::InvalidResponse { .. }
                | McpExecutionError::DuplicateToolName { .. }
                | McpExecutionError::ExportedNameCollision { .. }
                | McpExecutionError::RequestTimeout { .. }
        );
        let source = Box::<dyn Error + Send + Sync>::from(source);
        if business {
            mf_runtime::NodeBusinessFailedSnafu.into_error(source)
        } else {
            source.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_config(value: Value) -> Result<ResolvedConfig, NodeBuildError> {
        Ok(PreparedConfig::parse(value)?.resolve(&ExecutionContext::default())?)
    }

    #[test]
    fn configuration_accepts_valid_endpoints_defaults_and_custom_headers() {
        let valid = json!({
            "endpoint": "https://mcp.example.test/v1/mcp",
            "headers": {"X-Tenant": "acme"},
            "timeout_ms": 5000,
            "capture_errors": true
        });
        validate_config(valid.clone()).unwrap();
        let resolved = parse_config(valid).unwrap();
        assert_eq!(resolved.endpoint, "https://mcp.example.test/v1/mcp");
        assert_eq!(resolved.timeout_ms, 5000);
        assert!(resolved.capture_errors);
        assert_eq!(resolved.headers.len(), 1);
        assert_eq!(resolved.headers[0].0.as_str(), "x-tenant");
        assert_eq!(resolved.headers[0].1.to_str().unwrap(), "acme");
    }

    #[test]
    fn configuration_rejects_unknown_fields_literal_tokens_and_reserved_headers() {
        for invalid in [
            json!({}),
            json!({"endpoint": "   "}),
            json!({"endpoint": "/mcp"}),
            json!({"endpoint": "ftp://example.test/mcp"}),
            json!({"endpoint": "https://user:pass@example.test/mcp"}),
            json!({"endpoint": "https://example.test/mcp#frag"}),
            json!({"endpoint": "https://example.test/mcp", "token": "literal-secret"}),
            json!({"endpoint": "https://example.test/mcp", "token_env": ""}),
            json!({"endpoint": "https://example.test/mcp", "token_env": "BAD=NAME"}),
            json!({
                "endpoint": "https://example.test/mcp",
                "token_env": {"$ref": "params.token_env"}
            }),
            json!({
                "endpoint": "https://example.test/mcp",
                "token": {"$ref": "params.token"},
                "token_env": "MCP_TOKEN"
            }),
            json!({"endpoint": "https://example.test/mcp", "timeout_ms": 0}),
            json!({"endpoint": "https://example.test/mcp", "unknown": true}),
            json!({
                "endpoint": "https://example.test/mcp",
                "headers": "not-an-object"
            }),
            json!({
                "endpoint": "https://example.test/mcp",
                "headers": {"Authorization": "Bearer secret"}
            }),
            json!({
                "endpoint": "https://example.test/mcp",
                "headers": {"Mcp-Session-Id": "forged"}
            }),
            json!({
                "endpoint": "https://example.test/mcp",
                "headers": {"Bad Header": "value"}
            }),
            json!({
                "endpoint": "https://example.test/mcp",
                "headers": {"X-Bad": "line1\nline2"}
            }),
        ] {
            let err = PreparedConfig::parse(invalid.clone())
                .err()
                .unwrap_or_else(|| panic!("expected config rejection for {invalid}"));
            assert!(!err.to_string().is_empty(), "empty error for {invalid}");
        }
        let bad_name = validate_header_name("Bad Header").unwrap_err();
        assert!(bad_name.source().is_some());
        let bad_value = validate_header_value("X-Bad", "line1\nline2").unwrap_err();
        assert!(bad_value.source().is_some());
    }

    #[test]
    fn templates_collect_context_references_for_fields_and_headers() {
        let prepared = PreparedConfig::parse(json!({
            "endpoint": {"$ref": "params.endpoint"},
            "token": {"$ref": "params.token"},
            "headers": {
                "X-Trace": {"$ref": "params.trace_id"},
                "X-Static": "ok"
            },
            "timeout_ms": {"$ref": "params.timeout_ms"}
        }))
        .unwrap();
        let refs = prepared.references();
        assert_eq!(refs.len(), 4);
        assert!(refs.iter().any(|r| r.output == "params.endpoint"));
        assert!(refs.iter().any(|r| r.output == "params.token"));
        assert!(refs.iter().any(|r| r.output == "params.trace_id"));
        assert!(refs.iter().any(|r| r.output == "params.timeout_ms"));

        let dynamic = PreparedConfig::parse(json!({
            "endpoint": "https://mcp.example.test/mcp",
            "headers": {"$ref": "params.headers"}
        }))
        .unwrap();
        assert!(
            dynamic
                .references()
                .iter()
                .any(|r| r.output == "params.headers")
        );
        let mut ctx = ExecutionContext::default();
        ctx.set_actor_references(
            mf_runtime::Outputs::from([(
                "params.headers".into(),
                json!({"X-Dynamic": "yes"}).into(),
            )]),
            std::collections::BTreeSet::new(),
        );
        let resolved = dynamic.resolve(&ctx).unwrap();
        assert_eq!(resolved.headers.len(), 1);
        assert_eq!(resolved.headers[0].0.as_str(), "x-dynamic");
        assert_eq!(resolved.headers[0].1.to_str().unwrap(), "yes");
    }

    #[test]
    fn resolve_token_reads_env_and_errors_format_cleanly() {
        let missing = parse_config(json!({
            "endpoint": "https://mcp.example.test/mcp",
            "token_env": "MFN_MCP_TEST_MISSING_ENV_VAR_9F8E"
        }))
        .unwrap();
        let err = missing.resolve_token().unwrap_err();
        assert!(format!("{err:?}").contains("MFN_MCP_TEST_MISSING_ENV_VAR_9F8E"));
        let node_err: NodeExecutionError = err.into();
        assert!(node_err.to_string().contains("credential variable"));

        let var_name = "MFN_MCP_TEST_TOKEN_ENV_VALUE";
        // SAFETY: unit test uses a unique process-local test variable name.
        unsafe { std::env::set_var(var_name, "   ") };
        let empty = parse_config(json!({
            "endpoint": "https://mcp.example.test/mcp",
            "token_env": var_name
        }))
        .unwrap();
        assert!(matches!(
            empty.resolve_token(),
            Err(McpExecutionError::EmptyCredentials { .. })
        ));
        unsafe { std::env::set_var(var_name, "  secret-from-env  ") };
        assert_eq!(
            empty.resolve_token().unwrap().as_deref(),
            Some("secret-from-env")
        );
        unsafe { std::env::remove_var(var_name) };

        assert_eq!(
            sanitize_endpoint_for_telemetry("https://mcp.example.test/v1?secret=1#frag"),
            "https://mcp.example.test/v1"
        );
        assert_eq!(sanitize_endpoint_for_telemetry("not a url"), "<invalid>");
    }
}
