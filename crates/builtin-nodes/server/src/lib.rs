//! Built-in nodes for managing workflow runs, chat sessions, and schedules on a miniflow server.

mod chat;
mod runs;
mod schedules;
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
    RUN_CANCEL_KIND, RUN_GET_KIND, RUN_LIST_KIND, RUN_LOGS_KIND, RUN_SPANS_KIND, RUN_START_KIND,
    RunCancelInputs, RunCancelOutputs, RunGetInputs, RunGetOutputs, RunListInputs, RunListOutputs,
    RunLogsInputs, RunLogsOutputs, RunSpansInputs, RunSpansOutputs, RunStartInputs,
    RunStartOutputs, prepare_run_cancel, prepare_run_get, prepare_run_list, prepare_run_logs,
    prepare_run_spans, prepare_run_start,
};
pub use schedules::{
    SCHEDULE_CREATE_KIND, SCHEDULE_DELETE_KIND, SCHEDULE_GET_KIND, SCHEDULE_LIST_KIND,
    SCHEDULE_UPDATE_KIND, ScheduleCreateInputs, ScheduleCreateOutputs, ScheduleDeleteInputs,
    ScheduleDeleteOutputs, ScheduleGetInputs, ScheduleGetOutputs, ScheduleListInputs,
    ScheduleListOutputs, ScheduleUpdateInputs, ScheduleUpdateOutputs, prepare_schedule_create,
    prepare_schedule_delete, prepare_schedule_get, prepare_schedule_list, prepare_schedule_update,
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

pub(crate) fn encode_query_component(raw: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("v", raw);
    serializer
        .finish()
        .strip_prefix("v=")
        .unwrap_or_default()
        .to_owned()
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
        assert!(
            PreparedConfig::parse(json!({
                "endpoint": "http://127.0.0.1:8787",
                "token_env": {"$ref": "params.var"}
            }))
            .is_err()
        );
    }

    fn spawn_mock_http(
        responses: Vec<(u16, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    fn sample_snapshot_json(phase: &str) -> Value {
        json!({
            "session": {
                "id": "s1",
                "profile": "default",
                "title": "Demo",
                "title_source": "manual",
                "title_revision": 0,
                "archived": false,
                "created_at": 1,
                "updated_at": 1,
                "next_sequence": 1,
                "context_revision": 2
            },
            "revision": 3,
            "event_seq": 1,
            "history_version": 1,
            "phase": phase,
            "preview": { "revision": 0, "segments": [], "incomplete": false, "subagents": [] }
        })
    }

    #[test]
    fn nodes_cover_edge_branches_errors_phases_and_unix_auth() {
        use mf_runtime::{NodeRegistry, StreamCancellation};

        let registry = NodeRegistry::from_inventory().unwrap();
        let mut ctx = ExecutionContext::default();

        // Exercise ServerExecutionError Debug, non-business conversion, and token_env branches.
        let dbg_err = ServerExecutionError::EmptyCredentials {
            variable: "MF_EMPTY".into(),
        };
        assert!(format!("{dbg_err:?}").contains("MF_EMPTY"));
        let _exec_err: NodeExecutionError = dbg_err.into();

        // Missing token_env returns Credentials error.
        let missing_env_cfg = json!({
            "endpoint": "http://127.0.0.1:1",
            "token_env": "MFN_SERVER_DEFINITELY_UNSET_VAR_9981"
        });
        let node = registry
            .get(RUN_LIST_KIND)
            .unwrap()
            .instantiate(missing_env_cfg)
            .unwrap();
        assert!(
            node.execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut ctx)
                .is_err()
        );

        // Pre-cancelled context propagates cancellation through FutureExecutionError.
        let mut cancelled_ctx = ExecutionContext::default();
        let cancel = StreamCancellation::default();
        cancel.cancel(
            mf_runtime::StreamExecutionSnafu {
                message: "cancelled in test",
            }
            .build(),
        );
        cancelled_ctx.set_cancellation(cancel);
        let node = registry
            .get(RUN_LIST_KIND)
            .unwrap()
            .instantiate(json!({"endpoint": "http://127.0.0.1:1"}))
            .unwrap();
        assert!(
            node.execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut cancelled_ctx)
                .is_err()
        );

        // Mock HTTP server exercises ErrorReply (ServerApi), plain text error (ServerStatus),
        // RunState::Failed, top-level chat paths (flow=None), after query encoding,
        // max_title_chars, SubmitTurnReply::Queued, and all SessionPhase strings.
        let responses = vec![
            (
                404,
                json!({"code": "not_found", "message": "missing run"}).to_string(),
            ),
            (502, "bad gateway".to_owned()),
            (
                200,
                json!({
                    "run_id": "r1",
                    "workflow_id": "wf",
                    "state": "failed",
                    "created_at_ms": 1,
                    "elapsed_ms": 5,
                    "error": "boom"
                })
                .to_string(),
            ),
            (
                200,
                json!({"sessions": [], "next_after": "cursor+1"}).to_string(),
            ),
            (
                201,
                json!({
                    "id": "s1",
                    "profile": "default",
                    "title": "Demo",
                    "title_source": "manual",
                    "title_revision": 0,
                    "archived": false,
                    "created_at": 1,
                    "updated_at": 1,
                    "next_sequence": 1,
                    "context_revision": 0
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "kind": "queued",
                    "id": 9,
                    "snapshot": sample_snapshot_json("ready")
                })
                .to_string(),
            ),
            (200, sample_snapshot_json("running").to_string()),
            (200, sample_snapshot_json("stopping").to_string()),
            (200, sample_snapshot_json("failed").to_string()),
            (200, sample_snapshot_json("cancelled").to_string()),
            (200, sample_snapshot_json("unsaved").to_string()),
        ];
        let (base, handle) = spawn_mock_http(responses);
        let cfg = json!({"endpoint": base});

        // 1. Structured API error (404).
        let err = registry
            .get(RUN_GET_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("run_id".into(), ValueRef::from("r1"))]),
                &mut ctx,
            )
            .unwrap_err();
        assert!(err.to_string().contains("missing run"));

        // 2. Non-JSON status error (502).
        let err = registry
            .get(RUN_LIST_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(Inputs::new(), &mut ctx)
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 502"));

        // 3. RunState::Failed.
        let failed = registry
            .get(RUN_GET_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("run_id".into(), ValueRef::from("r1"))]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(failed["state"].as_str(), Some("failed"));
        assert_eq!(failed["succeeded"].as_bool(), Some(false));

        // 4. chat_list_sessions with flow=None and after query parameter.
        let listed = registry
            .get(CHAT_LIST_SESSIONS_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("after".into(), ValueRef::from("a/b c"))]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(listed["next_after"].as_str(), Some("cursor+1"));

        // 5. chat_create_session with max_title_chars.
        let created = registry
            .get(CHAT_CREATE_SESSION_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("max_title_chars".into(), ValueRef::from(40_u64))]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(created["session_id"].as_str(), Some("s1"));

        // 6. chat_submit_turn Queued variant (flow=None).
        let queued = registry
            .get(CHAT_SUBMIT_TURN_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("session_id".into(), ValueRef::from("s1")),
                    ("prompt".into(), ValueRef::from("queued prompt")),
                    ("queue_if_busy".into(), ValueRef::from(true)),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(queued["kind"].as_str(), Some("queued"));
        assert_eq!(queued["queued_id"].as_u64(), Some(9));

        // 7-11. All remaining SessionPhase variants via chat_get_state.
        for expected in ["running", "stopping", "failed", "cancelled", "unsaved"] {
            let out = registry
                .get(CHAT_GET_STATE_KIND)
                .unwrap()
                .instantiate(cfg.clone())
                .unwrap()
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("session_id".into(), ValueRef::from("s1"))]),
                    &mut ctx,
                )
                .unwrap()
                .outputs;
            assert_eq!(out["phase"].as_str(), Some(expected));
        }
        let seen = handle.join().unwrap();
        assert!(seen[3].contains("after=a%2Fb+c"));

        // Input validation error branches across runs and chat nodes.
        for (kind, inputs) in [
            (
                RUN_GET_KIND,
                Inputs::from([("run_id".into(), ValueRef::from("../bad"))]),
            ),
            (
                RUN_GET_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("r1")),
                    ("wait".into(), ValueRef::from(true)),
                    ("poll_interval_ms".into(), ValueRef::from(1_u64)),
                ]),
            ),
            (
                CHAT_LIST_SESSIONS_KIND,
                Inputs::from([("limit".into(), ValueRef::from(0_u64))]),
            ),
            (
                CHAT_CREATE_SESSION_KIND,
                Inputs::from([("max_title_chars".into(), ValueRef::from(0_u64))]),
            ),
            (
                CHAT_GET_STATE_KIND,
                Inputs::from([
                    ("session_id".into(), ValueRef::from("s1")),
                    ("poll_interval_ms".into(), ValueRef::from(50_u64)),
                ]),
            ),
            (
                CHAT_GET_STATE_KIND,
                Inputs::from([
                    ("session_id".into(), ValueRef::from("s1")),
                    ("wait".into(), ValueRef::from(true)),
                    ("poll_interval_ms".into(), ValueRef::from(5_u64)),
                ]),
            ),
            (
                CHAT_SUBMIT_TURN_KIND,
                Inputs::from([
                    ("session_id".into(), ValueRef::from("s1")),
                    ("prompt".into(), ValueRef::from("   ")),
                ]),
            ),
            (
                CHAT_MESSAGES_KIND,
                Inputs::from([
                    ("session_id".into(), ValueRef::from("s1")),
                    ("start".into(), ValueRef::from(10_i64)),
                    ("end".into(), ValueRef::from(5_i64)),
                ]),
            ),
        ] {
            assert!(
                registry
                    .get(kind)
                    .unwrap()
                    .instantiate(cfg.clone())
                    .unwrap()
                    .execution
                    .as_task_node()
                    .unwrap()
                    .execute(inputs, &mut ctx)
                    .is_err(),
                "expected validation error for {kind}"
            );
        }

        // Connection-refused TCP + Unix socket failure branches & Unix Bearer header.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        assert!(
            registry
                .get(RUN_LIST_KIND)
                .unwrap()
                .instantiate(json!({"endpoint": format!("http://{closed_addr}")}))
                .unwrap()
                .execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut ctx)
                .is_err()
        );

        #[cfg(unix)]
        {
            use std::io::{Read, Write};
            use std::os::unix::net::UnixListener;

            assert!(
                registry
                    .get(RUN_LIST_KIND)
                    .unwrap()
                    .instantiate(json!({"endpoint": "unix:///tmp/mf-nonexistent-998123.sock"}))
                    .unwrap()
                    .execution
                    .as_task_node()
                    .unwrap()
                    .execute(Inputs::new(), &mut ctx)
                    .is_err()
            );

            // Unix socket with Bearer token from token_env + abrupt close error path.
            let sock_dir =
                std::env::temp_dir().join(format!("mfn-server-test-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&sock_dir);
            let sock_path = sock_dir.join("mock.sock");
            let _ = std::fs::remove_file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();
            let sock_handle = std::thread::spawn(move || {
                // First connection: verify Bearer header and return empty runs list.
                let (mut s1, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = s1.read(&mut buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = r#"{"runs":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s1.write_all(resp.as_bytes());
                let _ = s1.flush();
                // Second connection: immediately drop to exercise send/response failure.
                let (s2, _) = listener.accept().unwrap();
                drop(s2);
                req_text
            });

            // Use an existing non-empty env var (`PATH`) to test token_env resolution without mutating env.
            let unix_cfg = json!({
                "endpoint": format!("unix://{}", sock_path.display()),
                "token_env": "PATH"
            });
            let runs_out = registry
                .get(RUN_LIST_KIND)
                .unwrap()
                .instantiate(unix_cfg.clone())
                .unwrap()
                .execution
                .as_task_node()
                .unwrap()
                .execute(Inputs::new(), &mut ctx)
                .unwrap()
                .outputs;
            assert!(runs_out["runs"].as_array().unwrap().is_empty());
            assert!(
                registry
                    .get(RUN_LIST_KIND)
                    .unwrap()
                    .instantiate(unix_cfg)
                    .unwrap()
                    .execution
                    .as_task_node()
                    .unwrap()
                    .execute(Inputs::new(), &mut ctx)
                    .is_err()
            );
            let req_text = sock_handle.join().unwrap();
            assert!(
                req_text
                    .to_ascii_lowercase()
                    .contains("authorization: bearer ")
            );
            let _ = std::fs::remove_file(&sock_path);
            let _ = std::fs::remove_dir(&sock_dir);

            // Also test running inside an existing tokio runtime handle (`transport::context` Ok arm).
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _entered = rt.enter();
            let bound = transport::bind(async { 42usize }).unwrap();
            assert_eq!(rt.block_on(bound), 42);
        }
    }

    #[test]
    fn run_spans_and_run_logs_encode_filters_paginate_and_validate_inputs() {
        use mf_runtime::NodeRegistry;

        let registry = NodeRegistry::from_inventory().unwrap();
        let mut ctx = ExecutionContext::default();

        let responses = vec![
            (
                200,
                json!({
                    "run_id": "run-1",
                    "has_more": true,
                    "spans": [{
                        "run_id": "run-1",
                        "obs_seq": 1,
                        "trace_id": "aa".repeat(16),
                        "span_id": "bb".repeat(8),
                        "parent_span_id": "cc".repeat(8),
                        "name": "mf.node",
                        "kind": 1,
                        "start_time_unix_ns": 100,
                        "end_time_unix_ns": 500,
                        "duration_ns": 400,
                        "status_code": 2,
                        "status_message": "boom",
                        "attributes": { "mf.node.id": "params" }
                    }]
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "run_id": "run-1",
                    "has_more": false,
                    "spans": []
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "run_id": "run-1",
                    "has_more": true,
                    "logs": [{
                        "run_id": "run-1",
                        "obs_seq": 2,
                        "scope": "mf.workflow",
                        "event_name": "mf.node.finished",
                        "trace_id": "aa".repeat(16),
                        "span_id": "bb".repeat(8),
                        "time_unix_ns": 250,
                        "severity_number": 17,
                        "severity_text": "ERROR",
                        "body": "disk full",
                        "attributes": { "mf.node.id": "params" }
                    }]
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "run_id": "run-1",
                    "has_more": false,
                    "logs": []
                })
                .to_string(),
            ),
        ];
        let (base, handle) = spawn_mock_http(responses);
        let cfg = json!({ "endpoint": base });

        // 1. run_spans with flow + all filters + pagination.
        let spans_out = registry
            .get(RUN_SPANS_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("flow".into(), ValueRef::from("alpha")),
                    ("name".into(), ValueRef::from("mf.node")),
                    ("trace_id".into(), ValueRef::from("aa".repeat(16))),
                    ("span_id".into(), ValueRef::from("bb".repeat(8))),
                    ("parent_span_id".into(), ValueRef::from("cc".repeat(8))),
                    ("status".into(), ValueRef::from("ERROR")),
                    ("status_code".into(), ValueRef::from(2_i64)),
                    ("node_id".into(), ValueRef::from("params")),
                    ("min_duration_ns".into(), ValueRef::from(100_i64)),
                    ("contains".into(), ValueRef::from("a&b c")),
                    ("offset".into(), ValueRef::from(5_u64)),
                    ("limit".into(), ValueRef::from(1_u64)),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(spans_out["run_id"].as_str(), Some("run-1"));
        assert_eq!(spans_out["count"].as_u64(), Some(1));
        assert_eq!(spans_out["has_more"].as_bool(), Some(true));
        assert_eq!(spans_out["next_offset"].as_u64(), Some(6));
        assert_eq!(spans_out["spans"].as_array().unwrap().len(), 1);

        // 2. run_spans with top-level route + unset/ok status aliases + has_more=false.
        let spans_empty = registry
            .get(RUN_SPANS_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("status".into(), ValueRef::from("ok")),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(spans_empty["count"].as_u64(), Some(0));
        assert_eq!(spans_empty["has_more"].as_bool(), Some(false));
        assert!(spans_empty["next_offset"].is_null());

        // 3. run_logs with flow + all filters + pagination.
        let logs_out = registry
            .get(RUN_LOGS_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("flow".into(), ValueRef::from("alpha")),
                    ("scope".into(), ValueRef::from("mf.workflow")),
                    ("event_name".into(), ValueRef::from("mf.node.finished")),
                    ("severity".into(), ValueRef::from("error")),
                    ("severity_min".into(), ValueRef::from(17_i64)),
                    ("trace_id".into(), ValueRef::from("aa".repeat(16))),
                    ("span_id".into(), ValueRef::from("bb".repeat(8))),
                    ("node_id".into(), ValueRef::from("params")),
                    ("contains".into(), ValueRef::from("disk full")),
                    ("offset".into(), ValueRef::from(2_u64)),
                    ("limit".into(), ValueRef::from(1_u64)),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(logs_out["run_id"].as_str(), Some("run-1"));
        assert_eq!(logs_out["count"].as_u64(), Some(1));
        assert_eq!(logs_out["has_more"].as_bool(), Some(true));
        assert_eq!(logs_out["next_offset"].as_u64(), Some(3));
        assert_eq!(logs_out["logs"].as_array().unwrap().len(), 1);

        // 4. run_logs top-level route + warning alias + has_more=false.
        let logs_empty = registry
            .get(RUN_LOGS_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("severity".into(), ValueRef::from("warning")),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(logs_empty["count"].as_u64(), Some(0));
        assert_eq!(logs_empty["has_more"].as_bool(), Some(false));
        assert!(logs_empty["next_offset"].is_null());

        let seen = handle.join().unwrap();
        assert!(seen[0].starts_with("GET /api/v1/flows/alpha/runs/run-1/spans?"));
        assert!(seen[0].contains("name=mf.node"));
        assert!(seen[0].contains("status_code=2"));
        assert!(seen[0].contains("node_id=params"));
        assert!(seen[0].contains("min_duration_ns=100"));
        assert!(seen[0].contains("contains=a%26b+c"));
        assert!(seen[0].contains("offset=5"));
        assert!(seen[0].contains("limit=1"));

        assert!(seen[1].starts_with("GET /api/v1/runs/run-1/spans?status_code=1&limit=200 "));

        assert!(seen[2].starts_with("GET /api/v1/flows/alpha/runs/run-1/logs?"));
        assert!(seen[2].contains("scope=mf.workflow"));
        assert!(seen[2].contains("event_name=mf.node.finished"));
        assert!(seen[2].contains("severity_min=17"));
        assert!(seen[2].contains("node_id=params"));
        assert!(seen[2].contains("contains=disk+full"));
        assert!(seen[2].contains("offset=2"));
        assert!(seen[2].contains("limit=1"));

        assert!(seen[3].starts_with("GET /api/v1/runs/run-1/logs?severity_min=13&limit=200 "));

        // Validation error branches for run_spans and run_logs.
        for (kind, inputs) in [
            (
                RUN_SPANS_KIND,
                Inputs::from([("run_id".into(), ValueRef::from("../escape"))]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("limit".into(), ValueRef::from(0_u64)),
                ]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("limit".into(), ValueRef::from(2_001_u64)),
                ]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("status".into(), ValueRef::from("unknown")),
                ]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("status_code".into(), ValueRef::from(3_i64)),
                ]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("status".into(), ValueRef::from("ok")),
                    ("status_code".into(), ValueRef::from(2_i64)),
                ]),
            ),
            (
                RUN_SPANS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("min_duration_ns".into(), ValueRef::from(-1_i64)),
                ]),
            ),
            (
                RUN_LOGS_KIND,
                Inputs::from([("run_id".into(), ValueRef::from("bad/id"))]),
            ),
            (
                RUN_LOGS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("limit".into(), ValueRef::from(0_u64)),
                ]),
            ),
            (
                RUN_LOGS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("severity".into(), ValueRef::from("verbose")),
                ]),
            ),
            (
                RUN_LOGS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("severity_min".into(), ValueRef::from(25_i64)),
                ]),
            ),
            (
                RUN_LOGS_KIND,
                Inputs::from([
                    ("run_id".into(), ValueRef::from("run-1")),
                    ("severity".into(), ValueRef::from("info")),
                    ("severity_min".into(), ValueRef::from(17_i64)),
                ]),
            ),
        ] {
            assert!(
                registry
                    .get(kind)
                    .unwrap()
                    .instantiate(cfg.clone())
                    .unwrap()
                    .execution
                    .as_task_node()
                    .unwrap()
                    .execute(inputs, &mut ctx)
                    .is_err(),
                "expected validation error for {kind}"
            );
        }
    }
}
