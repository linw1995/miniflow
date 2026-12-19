//! Built-in nodes for managing workflow runs and chat sessions on a miniflow server.

mod chat;
mod runs;
mod transport;

pub use chat::{
    CHAT_CANCEL_SESSION_KIND, CHAT_CREATE_SESSION_KIND, CHAT_GET_STATE_KIND,
    CHAT_LIST_SESSIONS_KIND, CHAT_MESSAGES_KIND, CHAT_SUBMIT_TURN_KIND, ChatCancelSessionInputs,
    ChatCancelSessionOutputs, ChatCreateSessionInputs, ChatCreateSessionOutputs,
    ChatGetStateInputs, ChatGetStateOutputs, ChatListSessionsInputs, ChatListSessionsOutputs,
    ChatMessagesInputs, ChatMessagesOutputs, ChatSubmitTurnInputs, ChatSubmitTurnOutputs,
    prepare_chat_cancel_session, prepare_chat_create_session, prepare_chat_get_state,
    prepare_chat_list_sessions, prepare_chat_messages, prepare_chat_submit_turn,
};
pub use runs::{
    RUN_CANCEL_KIND, RUN_GET_KIND, RUN_LIST_KIND, RUN_START_KIND, RunCancelInputs,
    RunCancelOutputs, RunGetInputs, RunGetOutputs, RunListInputs, RunListOutputs, RunStartInputs,
    RunStartOutputs, prepare_run_cancel, prepare_run_get, prepare_run_list, prepare_run_start,
};

use mf_protocol::{ErrorCode, ErrorReply};
use mf_runtime::{
    ConfigTemplate, ContextReference, ExecutionContext, FutureExecutionError, Inputs,
    NodeBuildError, NodeExecutionError, Nullable, Shared, ValueRef, deserialize_config,
};
use reqwest::Method;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use snafu::{IntoError, OptionExt, ResultExt, Snafu, ensure};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub(crate) const DEFAULT_WAIT_TIMEOUT_MS: u64 = 300_000;

#[derive(mf_runtime::NodeInputs)]
struct Config {
    endpoint: String,
    token: Option<Shared<String>>,
    token_env: Option<String>,
    flow: Option<String>,
    timeout_ms: Option<u64>,
    wait_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerEndpoint {
    Http(String),
    #[cfg(unix)]
    Unix(PathBuf),
}

#[derive(Debug, Snafu)]
pub enum ServerConfigError {
    #[snafu(display("configuration `{field}` requires {requirement}"))]
    InvalidConfig {
        field: String,
        requirement: &'static str,
    },
    #[snafu(display("configuration `endpoint` is not a valid server URL: {source}"))]
    EndpointUrl { source: url::ParseError },
    #[snafu(display("invalid server node configuration: {source}"))]
    Decode {
        source: mf_runtime::InputDecodeError,
    },
    #[snafu(display("configuration `{field}`: {source}"))]
    Template {
        field: String,
        source: mf_runtime::ConfigTemplateError,
    },
    #[snafu(display("configuration `{field}` has an incompatible type: {source}"))]
    ConfigType {
        field: String,
        source: mf_runtime::TypeMismatch,
    },
}

impl From<ServerConfigError> for NodeBuildError {
    fn from(source: ServerConfigError) -> Self {
        Box::<dyn Error + Send + Sync>::from(source).into()
    }
}

pub(crate) struct PreparedConfig {
    fields: BTreeMap<String, ConfigTemplate>,
}

impl PreparedConfig {
    pub(crate) fn parse(value: Value) -> Result<Self, NodeBuildError> {
        let fields: BTreeMap<String, Value> = deserialize_config(value)?;
        ensure!(
            !(fields.contains_key("token") && fields.contains_key("token_env")),
            InvalidConfigSnafu {
                field: "token",
                requirement: "at most one credential source (`token` or `token_env`)",
            }
        );
        ensure!(
            fields.contains_key("endpoint"),
            InvalidConfigSnafu {
                field: "endpoint",
                requirement: "a server endpoint (`http://...`, `https://...`, or `unix://...`)",
            }
        );

        let ports = <Config as mf_runtime::NodeInputs>::ports();
        let mut templates = BTreeMap::new();
        for (field, value) in fields {
            let port =
                ports
                    .iter()
                    .find(|port| port.name == field)
                    .context(InvalidConfigSnafu {
                        field: &field,
                        requirement: "a supported server configuration field",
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
        Ok(Self { fields: templates })
    }

    pub(crate) fn references(&self) -> Vec<ContextReference> {
        self.fields
            .iter()
            .flat_map(|(field, value)| value.references(field))
            .collect()
    }

    fn resolve(&self, context: &ExecutionContext) -> Result<ResolvedConfig, ServerConfigError> {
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
        let config =
            <Config as mf_runtime::NodeInputs>::from_inputs(fields.clone()).context(DecodeSnafu)?;
        for (field, value) in &fields {
            validate_field(field, value)?;
        }
        let endpoint = parse_endpoint(&config.endpoint)?;
        Ok(ResolvedConfig {
            endpoint,
            token: config.token,
            token_env: config.token_env,
            default_flow: config.flow,
            timeout_ms: config.timeout_ms,
            wait_timeout_ms: config.wait_timeout_ms,
        })
    }
}

pub(crate) struct ResolvedConfig {
    pub(crate) endpoint: ServerEndpoint,
    pub(crate) token: Option<Shared<String>>,
    pub(crate) token_env: Option<String>,
    pub(crate) default_flow: Option<String>,
    pub(crate) timeout_ms: Option<u64>,
    pub(crate) wait_timeout_ms: Option<u64>,
}

impl ResolvedConfig {
    pub(crate) fn timeout_ms(
        &self,
        waiting: bool,
        input_timeout_ms: Option<u64>,
    ) -> Result<u64, ServerExecutionError> {
        if let Some(ms) = input_timeout_ms {
            ensure!(
                ms > 0,
                InvalidInputSnafu {
                    path: "/timeout_ms",
                    requirement: "a positive integer",
                }
            );
            return Ok(ms);
        }
        if waiting {
            Ok(self
                .wait_timeout_ms
                .or(self.timeout_ms)
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS))
        } else {
            Ok(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
        }
    }

    pub(crate) fn resolve_token(&self) -> Result<Option<String>, ServerExecutionError> {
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

    pub(crate) fn resolve_flow<'a>(
        &'a self,
        input_flow: Option<&'a str>,
    ) -> Result<Option<&'a str>, ServerExecutionError> {
        let candidate = input_flow.or(self.default_flow.as_deref());
        if let Some(flow) = candidate {
            validate_path_segment(flow, "/flow")?;
            Ok(Some(flow))
        } else {
            Ok(None)
        }
    }
}

fn parse_endpoint(raw: &str) -> Result<ServerEndpoint, ServerConfigError> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "a nonblank server URL",
        }
    );
    if let Some(path) = trimmed.strip_prefix("unix://") {
        #[cfg(unix)]
        {
            ensure!(
                !path.is_empty(),
                InvalidConfigSnafu {
                    field: "endpoint",
                    requirement: "a socket path after `unix://`",
                }
            );
            return Ok(ServerEndpoint::Unix(PathBuf::from(path)));
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            return InvalidConfigSnafu {
                field: "endpoint",
                requirement: "an HTTP or HTTPS URL on non-Unix platforms",
            }
            .fail();
        }
    }
    let url = url::Url::parse(trimmed).context(EndpointUrlSnafu)?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "an absolute HTTP, HTTPS, or Unix socket URL",
        }
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        InvalidConfigSnafu {
            field: "endpoint",
            requirement: "no embedded credentials, query, or fragment",
        }
    );
    Ok(ServerEndpoint::Http(
        url.as_str().trim_end_matches('/').to_owned(),
    ))
}

fn validate_field(field: &str, value: &ValueRef) -> Result<(), ServerConfigError> {
    let requirement = match field {
        "token_env"
            if value.as_str().unwrap().trim().is_empty()
                || value.as_str().unwrap().contains(['=', '\0']) =>
        {
            Some("a nonblank valid environment-variable name")
        }
        "timeout_ms" | "wait_timeout_ms" if value.as_u64() == Some(0) => Some("a positive integer"),
        "flow" if !is_valid_segment(value.as_str().unwrap()) => {
            Some("a nonblank flow name without '/', '?', or '#'")
        }
        "endpoint" => {
            parse_endpoint(value.as_str().unwrap())?;
            None
        }
        _ => None,
    };
    if let Some(requirement) = requirement {
        return InvalidConfigSnafu { field, requirement }.fail();
    }
    Ok(())
}

fn is_valid_segment(raw: &str) -> bool {
    !raw.trim().is_empty()
        && !raw.contains(['/', '\\', '?', '#', '\0'])
        && raw != "."
        && raw != ".."
}

pub(crate) fn validate_path_segment(
    value: &str,
    path: &'static str,
) -> Result<(), ServerExecutionError> {
    ensure!(
        is_valid_segment(value),
        InvalidInputSnafu {
            path,
            requirement: "a nonblank identifier without '/', '\\', '?', or '#'",
        }
    );
    Ok(())
}

pub(crate) fn nullable<T>(value: Option<T>) -> Nullable<T> {
    match value {
        Some(value) => Nullable::Value(value),
        None => Nullable::Null,
    }
}

pub(crate) fn to_value_ref<T: Serialize>(
    operation: &'static str,
    value: &T,
) -> Result<ValueRef, ServerExecutionError> {
    let json = serde_json::to_value(value).context(EncodeRequestSnafu { operation })?;
    Ok(ValueRef::from(json))
}

#[derive(Snafu)]
pub enum ServerExecutionError {
    #[snafu(transparent)]
    Configuration { source: ServerConfigError },
    #[snafu(display("server node input `{path}` requires {requirement}"))]
    InvalidInput {
        path: String,
        requirement: &'static str,
    },
    #[snafu(display("could not read server credential variable `{variable}`"))]
    Credentials {
        variable: String,
        source: std::env::VarError,
    },
    #[snafu(display("server credential variable `{variable}` is empty"))]
    EmptyCredentials { variable: String },
    #[snafu(display("could not initialize the server HTTP client"))]
    ClientInitialization { source: Arc<reqwest::Error> },
    #[snafu(display("could not initialize the server HTTP reactor"))]
    RuntimeInitialization { source: Arc<std::io::Error> },
    #[snafu(display("server {operation} request failed: {message}"))]
    Request {
        operation: &'static str,
        message: String,
    },
    #[snafu(display("server {operation} rejected with HTTP {status} ({code:?}): {message}"))]
    ServerApi {
        operation: &'static str,
        status: u16,
        code: ErrorCode,
        message: String,
    },
    #[snafu(display("server {operation} failed with HTTP {status}: {body}"))]
    ServerStatus {
        operation: &'static str,
        status: u16,
        body: String,
    },
    #[snafu(display("could not encode server {operation} payload: {source}"))]
    EncodeRequest {
        operation: &'static str,
        source: serde_json::Error,
    },
    #[snafu(display("could not decode server {operation} response: {source}"))]
    DecodeResponse {
        operation: &'static str,
        source: serde_json::Error,
    },
    #[snafu(display("server {operation} timed out after {timeout_ms} ms"))]
    RequestTimeout {
        operation: &'static str,
        timeout_ms: u64,
        source: FutureExecutionError,
    },
    #[snafu(display("server timeout exceeds the monotonic clock range"))]
    DeadlineRange,
    #[snafu(transparent)]
    Future { source: FutureExecutionError },
}

impl fmt::Debug for ServerExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerExecutionError")
            .field("message", &format_args!("{self}"))
            .finish()
    }
}

impl From<ServerExecutionError> for NodeExecutionError {
    fn from(source: ServerExecutionError) -> Self {
        let business = matches!(
            source,
            ServerExecutionError::InvalidInput { .. }
                | ServerExecutionError::ServerApi { .. }
                | ServerExecutionError::ServerStatus { .. }
                | ServerExecutionError::RequestTimeout { .. }
        );
        let source = Box::<dyn Error + Send + Sync>::from(source);
        if business {
            mf_runtime::NodeBusinessFailedSnafu.into_error(source)
        } else {
            source.into()
        }
    }
}

#[derive(Default)]
pub(crate) struct ServerClient {
    inner: OnceLock<Result<reqwest::Client, Arc<reqwest::Error>>>,
}

pub(crate) struct JsonRequest<'a, Req> {
    pub(crate) method: Method,
    pub(crate) path_and_query: &'a str,
    pub(crate) body: Option<&'a Req>,
    pub(crate) operation: &'static str,
    pub(crate) timeout_ms: Option<u64>,
}

impl ServerClient {
    fn http_client(&self) -> Result<reqwest::Client, ServerExecutionError> {
        self.inner
            .get_or_init(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .pool_max_idle_per_host(0)
                    .build()
                    .map_err(Arc::new)
            })
            .as_ref()
            .cloned()
            .map_err(Arc::clone)
            .context(ClientInitializationSnafu)
    }

    pub(crate) fn resolve_config(
        &self,
        config: &PreparedConfig,
        context: &ExecutionContext,
    ) -> Result<ResolvedConfig, NodeExecutionError> {
        config
            .resolve(context)
            .map_err(ServerExecutionError::from)
            .map_err(Into::into)
    }

    pub(crate) fn request_with_resolved<Req, Resp>(
        &self,
        resolved: &ResolvedConfig,
        request: JsonRequest<'_, Req>,
        context: &ExecutionContext,
    ) -> Result<Resp, NodeExecutionError>
    where
        Req: Serialize + Sync,
        Resp: DeserializeOwned,
    {
        let origin = Instant::now();
        let timeout_ms = resolved.timeout_ms(false, request.timeout_ms)?;
        let deadline = origin
            .checked_add(Duration::from_millis(timeout_ms))
            .context(DeadlineRangeSnafu)?;
        self.execute_with_deadline(
            deadline,
            timeout_ms,
            request.operation,
            context,
            self.send_json_async(
                resolved,
                request.method,
                request.path_and_query,
                request.body,
                request.operation,
            ),
        )
    }

    pub(crate) fn execute_with_deadline<F, T>(
        &self,
        deadline: Instant,
        timeout_ms: u64,
        operation: &'static str,
        context: &ExecutionContext,
        future: F,
    ) -> Result<T, NodeExecutionError>
    where
        F: std::future::Future<Output = Result<T, ServerExecutionError>>,
    {
        let request_limit = |source| -> NodeExecutionError {
            match source {
                FutureExecutionError::DeadlineExceeded => RequestTimeoutSnafu {
                    operation,
                    timeout_ms,
                }
                .into_error(source)
                .into(),
                other => other.into(),
            }
        };
        context
            .check_future_limits(Some(deadline))
            .map_err(request_limit)?;
        let bound = transport::bind(future)?;
        let response = context
            .execute_future(bound, Some(deadline))
            .map_err(request_limit)??;
        context
            .check_future_limits(Some(deadline))
            .map_err(request_limit)?;
        Ok(response)
    }

    pub(crate) async fn send_json_async<Req, Resp>(
        &self,
        resolved: &ResolvedConfig,
        method: Method,
        path_and_query: &str,
        body: Option<&Req>,
        operation: &'static str,
    ) -> Result<Resp, ServerExecutionError>
    where
        Req: Serialize + Sync,
        Resp: DeserializeOwned,
    {
        let token = resolved.resolve_token()?;
        let payload = body
            .map(serde_json::to_vec)
            .transpose()
            .context(EncodeRequestSnafu { operation })?;

        let (status, bytes) = match &resolved.endpoint {
            ServerEndpoint::Http(base) => {
                let url = format!("{base}{path_and_query}");
                let mut builder = self.http_client()?.request(method, url);
                if let Some(token) = token {
                    builder = builder.bearer_auth(token);
                }
                if let Some(payload) = payload {
                    builder = builder
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(payload);
                }
                let response = builder.send().await.map_err(|err| {
                    RequestSnafu {
                        operation,
                        message: err.to_string(),
                    }
                    .build()
                })?;
                let status = response.status().as_u16();
                let bytes = response.bytes().await.map_err(|err| {
                    RequestSnafu {
                        operation,
                        message: err.to_string(),
                    }
                    .build()
                })?;
                (status, bytes.to_vec())
            }
            #[cfg(unix)]
            ServerEndpoint::Unix(path) => {
                send_unix_http(
                    path,
                    method,
                    path_and_query,
                    token.as_deref(),
                    payload,
                    operation,
                )
                .await?
            }
        };

        if !(200..300).contains(&status) {
            if let Ok(reply) = serde_json::from_slice::<ErrorReply>(&bytes) {
                return ServerApiSnafu {
                    operation,
                    status,
                    code: reply.code,
                    message: reply.message,
                }
                .fail();
            }
            let body = String::from_utf8_lossy(&bytes).trim().to_owned();
            return ServerStatusSnafu {
                operation,
                status,
                body,
            }
            .fail();
        }
        serde_json::from_slice(&bytes).context(DecodeResponseSnafu { operation })
    }
}

#[cfg(unix)]
async fn send_unix_http(
    socket_path: &std::path::Path,
    method: Method,
    path_and_query: &str,
    token: Option<&str>,
    payload: Option<Vec<u8>>,
    operation: &'static str,
) -> Result<(u16, Vec<u8>), ServerExecutionError> {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request,
        client::conn::http1,
        header::{AUTHORIZATION, CONTENT_TYPE, HOST},
    };
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(socket_path).await.map_err(|err| {
        RequestSnafu {
            operation,
            message: format!(
                "could not connect to unix socket {}: {err}",
                socket_path.display()
            ),
        }
        .build()
    })?;
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| {
            RequestSnafu {
                operation,
                message: err.to_string(),
            }
            .build()
        })?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let hyper_method = hyper::Method::from_bytes(method.as_str().as_bytes()).map_err(|err| {
        RequestSnafu {
            operation,
            message: err.to_string(),
        }
        .build()
    })?;
    let mut req = Request::builder()
        .method(hyper_method)
        .uri(path_and_query)
        .header(HOST, "localhost");
    if let Some(token) = token {
        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = if let Some(payload) = payload {
        req = req.header(CONTENT_TYPE, "application/json");
        Full::new(Bytes::from(payload))
    } else {
        Full::new(Bytes::new())
    };
    let request = req.body(body).map_err(|err| {
        RequestSnafu {
            operation,
            message: err.to_string(),
        }
        .build()
    })?;
    let response = sender.send_request(request).await.map_err(|err| {
        RequestSnafu {
            operation,
            message: err.to_string(),
        }
        .build()
    })?;
    let status = response.status().as_u16();
    let collected = response.into_body().collect().await.map_err(|err| {
        RequestSnafu {
            operation,
            message: err.to_string(),
        }
        .build()
    })?;
    Ok((status, collected.to_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_config(value: Value) -> Result<ResolvedConfig, NodeBuildError> {
        Ok(PreparedConfig::parse(value)?.resolve(&ExecutionContext::default())?)
    }

    #[test]
    fn configuration_accepts_http_https_and_unix_endpoints() {
        let http = parse_config(json!({
            "endpoint": "http://127.0.0.1:8787/",
            "flow": "alpha",
            "timeout_ms": 5000
        }))
        .unwrap();
        assert_eq!(
            http.endpoint,
            ServerEndpoint::Http("http://127.0.0.1:8787".into())
        );
        assert_eq!(http.default_flow.as_deref(), Some("alpha"));
        assert_eq!(http.timeout_ms(false, None).unwrap(), 5000);
        assert_eq!(http.timeout_ms(true, None).unwrap(), 5000);
        assert_eq!(http.timeout_ms(true, Some(1500)).unwrap(), 1500);
        assert!(http.timeout_ms(false, Some(0)).is_err());

        let split_timeouts = parse_config(json!({
            "endpoint": "http://127.0.0.1:8787",
            "wait_timeout_ms": 600_000
        }))
        .unwrap();
        assert_eq!(
            split_timeouts.timeout_ms(false, None).unwrap(),
            DEFAULT_TIMEOUT_MS
        );
        assert_eq!(split_timeouts.timeout_ms(true, None).unwrap(), 600_000);

        let default_timeouts = parse_config(json!({
            "endpoint": "http://127.0.0.1:8787"
        }))
        .unwrap();
        assert_eq!(
            default_timeouts.timeout_ms(false, None).unwrap(),
            DEFAULT_TIMEOUT_MS
        );
        assert_eq!(
            default_timeouts.timeout_ms(true, None).unwrap(),
            DEFAULT_WAIT_TIMEOUT_MS
        );

        #[cfg(unix)]
        {
            let unix = parse_config(json!({
                "endpoint": "unix:///tmp/mf-server.sock",
                "token_env": "MF_TOKEN"
            }))
            .unwrap();
            assert_eq!(
                unix.endpoint,
                ServerEndpoint::Unix(PathBuf::from("/tmp/mf-server.sock"))
            );
            assert_eq!(unix.token_env.as_deref(), Some("MF_TOKEN"));
        }
    }

    #[test]
    fn configuration_rejects_invalid_endpoints_literal_tokens_and_conflicts() {
        for invalid in [
            json!({}),
            json!({"endpoint": ""}),
            json!({"endpoint": "ftp://example.com"}),
            json!({"endpoint": "http://user:pass@127.0.0.1:8787"}),
            json!({"endpoint": "http://127.0.0.1:8787?q=1"}),
            json!({"endpoint": "http://127.0.0.1:8787#frag"}),
            json!({"endpoint": "unix://"}),
            json!({"endpoint": "http://127.0.0.1:8787", "token": "literal-secret"}),
            json!({"endpoint": "http://127.0.0.1:8787", "token_env": ""}),
            json!({"endpoint": "http://127.0.0.1:8787", "token_env": "BAD=NAME"}),
            json!({"endpoint": "http://127.0.0.1:8787", "token": {"$ref": "p.t"}, "token_env": "MF_TOKEN"}),
            json!({"endpoint": "http://127.0.0.1:8787", "timeout_ms": 0}),
            json!({"endpoint": "http://127.0.0.1:8787", "wait_timeout_ms": 0}),
            json!({"endpoint": "http://127.0.0.1:8787", "flow": "../escape"}),
            json!({"endpoint": "http://127.0.0.1:8787", "unknown": true}),
        ] {
            assert!(
                parse_config(invalid.clone()).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn templates_declare_context_references() {
        let prepared = PreparedConfig::parse(json!({
            "endpoint": {"$ref": "params.endpoint"},
            "token": {"$ref": "params.token"},
            "flow": {"$ref": "params.flow"},
            "timeout_ms": {"$ref": "params.timeout_ms"}
        }))
        .unwrap();
        assert_eq!(prepared.references().len(), 4);
    }
}
