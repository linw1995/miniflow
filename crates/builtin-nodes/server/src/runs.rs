use crate::{
    DeadlineRangeSnafu, EncodeRequestSnafu, InvalidInputSnafu, JsonRequest, PreparedConfig,
    ServerClient, ServerExecutionError, encode_query_component, nullable, to_value_ref,
    validate_path_segment,
};
use mf_protocol::workflow::{
    RunLogsReply, RunOutputReply, RunSpansReply, RunState, RunSummary, RunsListReply,
    StartRunReply, StartRunRequest,
};
use mf_runtime::{
    ExecutionContext, NodeBuildError, NodeExecutionError, NodeFactory, NodeMetadata,
    NodeRegistration, NodeValue, Nullable, PreparedNode, TypedNodeResult, TypedTaskNode, ValueRef,
};
use reqwest::Method;
use serde_json::{Map, Value};
use snafu::{OptionExt, ResultExt, ensure};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub const RUN_START_KIND: &str = "builtin.server.run_start";
pub const RUN_LIST_KIND: &str = "builtin.server.run_list";
pub const RUN_GET_KIND: &str = "builtin.server.run_get";
pub const RUN_CANCEL_KIND: &str = "builtin.server.run_cancel";
pub const RUN_SPANS_KIND: &str = "builtin.server.run_spans";
pub const RUN_LOGS_KIND: &str = "builtin.server.run_logs";

const DEFAULT_POLL_INTERVAL_MS: u64 = 100;
const MAX_OBSERVATION_LIMIT: u64 = 2_000;

fn default_observation_limit() -> u64 {
    200
}

fn append_query_param(path: &mut String, has_query: &mut bool, key: &str, value: &str) {
    path.push(if *has_query { '&' } else { '?' });
    *has_query = true;
    path.push_str(key);
    path.push('=');
    path.push_str(&encode_query_component(value));
}

fn parse_span_status_input(raw: &str) -> Result<i64, ServerExecutionError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "unset" => Ok(0),
        "ok" => Ok(1),
        "error" => Ok(2),
        _ => InvalidInputSnafu {
            path: "/status",
            requirement: "one of `unset`, `ok`, or `error`",
        }
        .fail(),
    }
}

fn parse_log_severity_input(raw: &str) -> Result<i64, ServerExecutionError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trace" => Ok(1),
        "debug" => Ok(5),
        "info" => Ok(9),
        "warn" | "warning" => Ok(13),
        "error" => Ok(17),
        "fatal" => Ok(21),
        _ => InvalidInputSnafu {
            path: "/severity",
            requirement: "one of `trace`, `debug`, `info`, `warn`, `error`, or `fatal`",
        }
        .fail(),
    }
}

fn run_state_str(state: RunState) -> String {
    match state {
        RunState::Running => "running",
        RunState::Succeeded => "succeeded",
        RunState::Failed => "failed",
        RunState::Cancelled => "cancelled",
    }
    .to_owned()
}

fn runs_collection_path(flow: Option<&str>) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/runs"),
        None => "/api/v1/runs".to_owned(),
    }
}

fn run_item_path(flow: Option<&str>, run_id: &str) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/runs/{run_id}"),
        None => format!("/api/v1/runs/{run_id}"),
    }
}

// --- builtin.server.run_start ---

#[derive(Debug, NodeValue)]
pub struct RunStartInputs {
    pub flow: Option<String>,
    pub inputs: Option<BTreeMap<String, ValueRef>>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunStartOutputs {
    pub run_id: String,
    pub flow: Nullable<String>,
    pub workflow_id: String,
    pub state: String,
    pub run: ValueRef,
}

struct RunStartNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunStartNode {
    type Input = RunStartInputs;
    type Output = RunStartOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let mut json_inputs = Map::new();
        if let Some(map) = inputs.inputs {
            for (k, v) in map {
                let encoded = serde_json::to_value(&v).context(EncodeRequestSnafu {
                    operation: "run_start",
                })?;
                json_inputs.insert(k, encoded);
            }
        }
        let body = StartRunRequest {
            flow: None,
            inputs: json_inputs,
        };
        let path = runs_collection_path(flow);
        let reply: StartRunReply = self.client.request_with_resolved(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: Some(&body),
                operation: "run_start",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let run = to_value_ref("run_start", &reply.run)?;
        Ok(RunStartOutputs {
            run_id: reply.run.run_id,
            flow: nullable(reply.run.flow),
            workflow_id: reply.run.workflow_id,
            state: run_state_str(reply.run.state),
            run,
        }
        .into())
    }
}

pub fn prepare_run_start(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunStartNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.run_list ---

#[derive(Debug, NodeValue)]
pub struct RunListInputs {
    pub flow: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunListOutputs {
    pub runs: Vec<ValueRef>,
}

struct RunListNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunListNode {
    type Input = RunListInputs;
    type Output = RunListOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = runs_collection_path(flow);
        let reply: RunsListReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "run_list",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let runs = reply
            .runs
            .iter()
            .map(|r| to_value_ref("run_list", r))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RunListOutputs { runs }.into())
    }
}

pub fn prepare_run_list(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunListNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.run_get ---

#[derive(Debug, NodeValue)]
pub struct RunGetInputs {
    pub run_id: String,
    pub flow: Option<String>,
    #[value(default)]
    pub wait: bool,
    #[value(default)]
    pub include_output: bool,
    pub poll_interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunGetOutputs {
    pub run_id: String,
    pub flow: Nullable<String>,
    pub workflow_id: String,
    pub state: String,
    pub finished: bool,
    pub succeeded: bool,
    pub exit_code: Nullable<i64>,
    pub stdout: Nullable<String>,
    pub stderr: Nullable<String>,
    pub capture_error: Nullable<String>,
    pub error: Nullable<String>,
    pub run: ValueRef,
}

struct RunGetNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunGetNode {
    type Input = RunGetInputs;
    type Output = RunGetOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.run_id, "/run_id")?;
        if !inputs.wait {
            ensure!(
                inputs.poll_interval_ms.is_none(),
                InvalidInputSnafu {
                    path: "/poll_interval_ms",
                    requirement: "wait=true (wait=false performs a single non-blocking query)",
                }
            );
        }
        let poll_interval_ms = inputs.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS);
        if inputs.wait {
            ensure!(
                (10..=10_000).contains(&poll_interval_ms),
                InvalidInputSnafu {
                    path: "/poll_interval_ms",
                    requirement: "an integer from 10 to 10000",
                }
            );
        }
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let item_path = run_item_path(flow, &inputs.run_id);
        let output_path = format!("{item_path}/output");
        let timeout_ms = resolved.timeout_ms(inputs.wait, inputs.timeout_ms)?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(timeout_ms))
            .context(DeadlineRangeSnafu)?;

        let (summary, output): (RunSummary, Option<RunOutputReply>) = self
            .client
            .execute_with_deadline(deadline, timeout_ms, "run_get", context, async {
                let summary = if inputs.wait {
                    let poll_interval = Duration::from_millis(poll_interval_ms);
                    loop {
                        let summary: RunSummary = self
                            .client
                            .send_json_async::<(), _>(
                                &resolved,
                                Method::GET,
                                &item_path,
                                None,
                                "run_get",
                            )
                            .await?;
                        if summary.state.is_terminal() {
                            break summary;
                        }
                        tokio::time::sleep(poll_interval).await;
                    }
                } else {
                    self.client
                        .send_json_async::<(), _>(
                            &resolved,
                            Method::GET,
                            &item_path,
                            None,
                            "run_get",
                        )
                        .await?
                };
                let output = if inputs.include_output {
                    Some(
                        self.client
                            .send_json_async::<(), _>(
                                &resolved,
                                Method::GET,
                                &output_path,
                                None,
                                "run_get",
                            )
                            .await?,
                    )
                } else {
                    None
                };
                Ok::<_, ServerExecutionError>((summary, output))
            })?;

        let capture_error = output
            .as_ref()
            .and_then(|o| o.capture_error.clone())
            .or_else(|| summary.capture_error.clone());
        let run = to_value_ref("run_get", &summary)?;
        Ok(RunGetOutputs {
            run_id: summary.run_id,
            flow: nullable(summary.flow),
            workflow_id: summary.workflow_id,
            state: run_state_str(summary.state),
            finished: summary.state.is_terminal(),
            succeeded: summary.state == RunState::Succeeded,
            exit_code: nullable(summary.exit_code.map(i64::from)),
            stdout: nullable(output.as_ref().map(|o| o.stdout.clone())),
            stderr: nullable(output.as_ref().map(|o| o.stderr.clone())),
            capture_error: nullable(capture_error),
            error: nullable(summary.error),
            run,
        }
        .into())
    }
}

pub fn prepare_run_get(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunGetNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.run_cancel ---

#[derive(Debug, NodeValue)]
pub struct RunCancelInputs {
    pub run_id: String,
    pub flow: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunCancelOutputs {
    pub run_id: String,
    pub flow: Nullable<String>,
    pub state: String,
    pub run: ValueRef,
}

struct RunCancelNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunCancelNode {
    type Input = RunCancelInputs;
    type Output = RunCancelOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.run_id, "/run_id")?;
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = format!("{}/cancel", run_item_path(flow, &inputs.run_id));
        let summary: RunSummary = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: None,
                operation: "run_cancel",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let run = to_value_ref("run_cancel", &summary)?;
        Ok(RunCancelOutputs {
            run_id: summary.run_id,
            flow: nullable(summary.flow),
            state: run_state_str(summary.state),
            run,
        }
        .into())
    }
}

pub fn prepare_run_cancel(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunCancelNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.run_spans ---

#[derive(Debug, NodeValue)]
pub struct RunSpansInputs {
    pub run_id: String,
    pub flow: Option<String>,
    pub name: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub status: Option<String>,
    pub status_code: Option<i64>,
    pub node_id: Option<String>,
    pub min_duration_ns: Option<i64>,
    pub contains: Option<String>,
    #[value(default)]
    pub offset: u64,
    #[value(default = "default_observation_limit")]
    pub limit: u64,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunSpansOutputs {
    pub run_id: String,
    pub count: u64,
    pub has_more: bool,
    pub next_offset: Nullable<u64>,
    pub spans: Vec<ValueRef>,
}

struct RunSpansNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunSpansNode {
    type Input = RunSpansInputs;
    type Output = RunSpansOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.run_id, "/run_id")?;
        ensure!(
            (1..=MAX_OBSERVATION_LIMIT).contains(&inputs.limit),
            InvalidInputSnafu {
                path: "/limit",
                requirement: "an integer from 1 to 2000",
            }
        );
        if let Some(code) = inputs.status_code {
            ensure!(
                (0..=2).contains(&code),
                InvalidInputSnafu {
                    path: "/status_code",
                    requirement: "0 (unset), 1 (ok), or 2 (error)",
                }
            );
        }
        let parsed_status = inputs
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(parse_span_status_input)
            .transpose()?;
        let effective_status = match (parsed_status, inputs.status_code) {
            (Some(a), Some(b)) if a != b => {
                return InvalidInputSnafu {
                    path: "/status",
                    requirement: "a value consistent with `status_code`",
                }
                .fail()
                .map_err(Into::into);
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };
        if let Some(min_dur) = inputs.min_duration_ns {
            ensure!(
                min_dur >= 0,
                InvalidInputSnafu {
                    path: "/min_duration_ns",
                    requirement: "a nonnegative integer",
                }
            );
        }

        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let mut path = format!("{}/spans", run_item_path(flow, &inputs.run_id));
        let mut has_query = false;
        if let Some(name) = inputs.name.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "name", name);
        }
        if let Some(trace_id) = inputs.trace_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "trace_id", trace_id);
        }
        if let Some(span_id) = inputs.span_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "span_id", span_id);
        }
        if let Some(parent_span_id) = inputs.parent_span_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "parent_span_id", parent_span_id);
        }
        if let Some(code) = effective_status {
            append_query_param(&mut path, &mut has_query, "status_code", &code.to_string());
        }
        if let Some(node_id) = inputs.node_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "node_id", node_id);
        }
        if let Some(min_dur) = inputs.min_duration_ns {
            append_query_param(
                &mut path,
                &mut has_query,
                "min_duration_ns",
                &min_dur.to_string(),
            );
        }
        if let Some(contains) = inputs.contains.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "contains", contains);
        }
        if inputs.offset > 0 {
            append_query_param(
                &mut path,
                &mut has_query,
                "offset",
                &inputs.offset.to_string(),
            );
        }
        append_query_param(
            &mut path,
            &mut has_query,
            "limit",
            &inputs.limit.to_string(),
        );

        let reply: RunSpansReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "run_spans",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let count = reply.spans.len() as u64;
        let next_offset = reply.has_more.then(|| inputs.offset.saturating_add(count));
        let spans = reply
            .spans
            .iter()
            .map(|span| to_value_ref("run_spans", span))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RunSpansOutputs {
            run_id: reply.run_id,
            count,
            has_more: reply.has_more,
            next_offset: nullable(next_offset),
            spans,
        }
        .into())
    }
}

pub fn prepare_run_spans(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunSpansNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.run_logs ---

#[derive(Debug, NodeValue)]
pub struct RunLogsInputs {
    pub run_id: String,
    pub flow: Option<String>,
    pub scope: Option<String>,
    pub event_name: Option<String>,
    pub severity: Option<String>,
    pub severity_min: Option<i64>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub node_id: Option<String>,
    pub contains: Option<String>,
    #[value(default)]
    pub offset: u64,
    #[value(default = "default_observation_limit")]
    pub limit: u64,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct RunLogsOutputs {
    pub run_id: String,
    pub count: u64,
    pub has_more: bool,
    pub next_offset: Nullable<u64>,
    pub logs: Vec<ValueRef>,
}

struct RunLogsNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for RunLogsNode {
    type Input = RunLogsInputs;
    type Output = RunLogsOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.run_id, "/run_id")?;
        ensure!(
            (1..=MAX_OBSERVATION_LIMIT).contains(&inputs.limit),
            InvalidInputSnafu {
                path: "/limit",
                requirement: "an integer from 1 to 2000",
            }
        );
        if let Some(sev) = inputs.severity_min {
            ensure!(
                (0..=24).contains(&sev),
                InvalidInputSnafu {
                    path: "/severity_min",
                    requirement: "an integer from 0 to 24",
                }
            );
        }
        let parsed_severity = inputs
            .severity
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(parse_log_severity_input)
            .transpose()?;
        let effective_severity = match (parsed_severity, inputs.severity_min) {
            (Some(a), Some(b)) if a != b => {
                return InvalidInputSnafu {
                    path: "/severity",
                    requirement: "a value consistent with `severity_min`",
                }
                .fail()
                .map_err(Into::into);
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };

        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let mut path = format!("{}/logs", run_item_path(flow, &inputs.run_id));
        let mut has_query = false;
        if let Some(scope) = inputs.scope.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "scope", scope);
        }
        if let Some(event_name) = inputs.event_name.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "event_name", event_name);
        }
        if let Some(sev) = effective_severity {
            append_query_param(&mut path, &mut has_query, "severity_min", &sev.to_string());
        }
        if let Some(trace_id) = inputs.trace_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "trace_id", trace_id);
        }
        if let Some(span_id) = inputs.span_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "span_id", span_id);
        }
        if let Some(node_id) = inputs.node_id.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "node_id", node_id);
        }
        if let Some(contains) = inputs.contains.as_deref().filter(|s| !s.is_empty()) {
            append_query_param(&mut path, &mut has_query, "contains", contains);
        }
        if inputs.offset > 0 {
            append_query_param(
                &mut path,
                &mut has_query,
                "offset",
                &inputs.offset.to_string(),
            );
        }
        append_query_param(
            &mut path,
            &mut has_query,
            "limit",
            &inputs.limit.to_string(),
        );

        let reply: RunLogsReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "run_logs",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let count = reply.logs.len() as u64;
        let next_offset = reply.has_more.then(|| inputs.offset.saturating_add(count));
        let logs = reply
            .logs
            .iter()
            .map(|log| to_value_ref("run_logs", log))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RunLogsOutputs {
            run_id: reply.run_id,
            count,
            has_more: reply.has_more,
            next_offset: nullable(next_offset),
            logs,
        }
        .into())
    }
}

pub fn prepare_run_logs(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        RunLogsNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

inventory::submit! {
    NodeRegistration { kind: RUN_START_KIND, factory: NodeFactory::Plain(prepare_run_start) }
}
inventory::submit! {
    NodeRegistration { kind: RUN_LIST_KIND, factory: NodeFactory::Plain(prepare_run_list) }
}
inventory::submit! {
    NodeRegistration { kind: RUN_GET_KIND, factory: NodeFactory::Plain(prepare_run_get) }
}
inventory::submit! {
    NodeRegistration { kind: RUN_CANCEL_KIND, factory: NodeFactory::Plain(prepare_run_cancel) }
}
inventory::submit! {
    NodeRegistration { kind: RUN_SPANS_KIND, factory: NodeFactory::Plain(prepare_run_spans) }
}
inventory::submit! {
    NodeRegistration { kind: RUN_LOGS_KIND, factory: NodeFactory::Plain(prepare_run_logs) }
}
