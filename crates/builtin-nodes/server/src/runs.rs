use crate::{
    DeadlineRangeSnafu, EncodeRequestSnafu, InvalidInputSnafu, JsonRequest, PreparedConfig,
    ServerClient, ServerExecutionError, nullable, to_value_ref, validate_path_segment,
};
use mf_protocol::workflow::{
    RunOutputReply, RunState, RunSummary, RunsListReply, StartRunReply, StartRunRequest,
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

const DEFAULT_POLL_INTERVAL_MS: u64 = 100;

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
