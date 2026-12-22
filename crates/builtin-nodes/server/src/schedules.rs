use crate::{
    EncodeRequestSnafu, InvalidInputSnafu, JsonRequest, PreparedConfig, ServerClient,
    ServerExecutionError, nullable, to_value_ref, validate_path_segment,
};
use mf_protocol::schedules::{
    CreateScheduleRequest, DeleteScheduleReply, ScheduleDispatchStatus, ScheduleInfo,
    ScheduleListReply, ScheduleState, UpdateScheduleRequest,
};
use mf_runtime::{
    ExecutionContext, NodeBuildError, NodeExecutionError, NodeFactory, NodeMetadata,
    NodeRegistration, NodeValue, Nullable, PreparedNode, TypedNodeResult, TypedTaskNode, ValueRef,
};
use reqwest::Method;
use serde_json::{Map, Value};
use snafu::{ResultExt, ensure};
use std::collections::BTreeMap;

pub const SCHEDULE_CREATE_KIND: &str = "builtin.server.schedule_create";
pub const SCHEDULE_LIST_KIND: &str = "builtin.server.schedule_list";
pub const SCHEDULE_GET_KIND: &str = "builtin.server.schedule_get";
pub const SCHEDULE_UPDATE_KIND: &str = "builtin.server.schedule_update";
pub const SCHEDULE_DELETE_KIND: &str = "builtin.server.schedule_delete";

fn default_enabled() -> bool {
    true
}

fn schedule_state_str(state: ScheduleState) -> String {
    match state {
        ScheduleState::Active => "active",
        ScheduleState::Paused => "paused",
        ScheduleState::Completed => "completed",
        ScheduleState::Expired => "expired",
    }
    .to_owned()
}

fn dispatch_status_str(status: ScheduleDispatchStatus) -> String {
    match status {
        ScheduleDispatchStatus::Dispatched => "dispatched",
        ScheduleDispatchStatus::Queued => "queued",
        ScheduleDispatchStatus::SkippedBusy => "skipped_busy",
        ScheduleDispatchStatus::MissedWindow => "missed_window",
        ScheduleDispatchStatus::DispatchFailed => "dispatch_failed",
    }
    .to_owned()
}

fn schedules_collection_path(flow: Option<&str>) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/schedules"),
        None => "/api/v1/schedules".to_owned(),
    }
}

fn schedule_item_path(flow: Option<&str>, schedule_id: &str) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/schedules/{schedule_id}"),
        None => format!("/api/v1/schedules/{schedule_id}"),
    }
}

fn encode_inputs_map(
    operation: &'static str,
    inputs: Option<BTreeMap<String, ValueRef>>,
) -> Result<Option<Map<String, Value>>, ServerExecutionError> {
    let Some(map) = inputs else {
        return Ok(None);
    };
    let mut out = Map::new();
    for (k, v) in map {
        let encoded = serde_json::to_value(&v).context(EncodeRequestSnafu { operation })?;
        out.insert(k, encoded);
    }
    Ok(Some(out))
}

// --- builtin.server.schedule_create ---

#[derive(Debug, NodeValue)]
pub struct ScheduleCreateInputs {
    pub expr: String,
    pub flow: Option<String>,
    pub name: Option<String>,
    pub timezone: Option<String>,
    #[value(default = "default_enabled")]
    pub enabled: bool,
    pub inputs: Option<BTreeMap<String, ValueRef>>,
    pub prompt: Option<String>,
    pub session_id: Option<String>,
    #[value(default)]
    pub queue_if_busy: bool,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ScheduleCreateOutputs {
    pub schedule_id: String,
    pub flow: String,
    pub expr: String,
    pub enabled: bool,
    pub state: String,
    pub next_window_start_ms: Nullable<i64>,
    pub next_window_end_ms: Nullable<i64>,
    pub planned_fire_at_ms: Nullable<i64>,
    pub schedule: ValueRef,
}

struct ScheduleCreateNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ScheduleCreateNode {
    type Input = ScheduleCreateInputs;
    type Output = ScheduleCreateOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        ensure!(
            !inputs.expr.trim().is_empty(),
            InvalidInputSnafu {
                path: "/expr",
                requirement: "a nonblank schedule expression",
            }
        );
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = schedules_collection_path(flow);
        let json_inputs = encode_inputs_map("schedule_create", inputs.inputs)?;
        let body = CreateScheduleRequest {
            flow: None,
            name: inputs.name,
            expr: inputs.expr,
            timezone: inputs.timezone,
            enabled: inputs.enabled,
            inputs: json_inputs,
            prompt: inputs.prompt,
            session_id: inputs.session_id,
            queue_if_busy: inputs.queue_if_busy,
        };
        let info: ScheduleInfo = self.client.request_with_resolved(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: Some(&body),
                operation: "schedule_create",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let schedule = to_value_ref("schedule_create", &info)?;
        Ok(ScheduleCreateOutputs {
            schedule_id: info.id,
            flow: info.flow,
            expr: info.expr,
            enabled: info.enabled,
            state: schedule_state_str(info.state),
            next_window_start_ms: nullable(info.next_window_start_ms),
            next_window_end_ms: nullable(info.next_window_end_ms),
            planned_fire_at_ms: nullable(info.planned_fire_at_ms),
            schedule,
        }
        .into())
    }
}

pub fn prepare_schedule_create(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ScheduleCreateNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.schedule_list ---

#[derive(Debug, NodeValue)]
pub struct ScheduleListInputs {
    pub flow: Option<String>,
    pub enabled: Option<bool>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ScheduleListOutputs {
    pub server_time_ms: i64,
    pub schedules: Vec<ValueRef>,
}

struct ScheduleListNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ScheduleListNode {
    type Input = ScheduleListInputs;
    type Output = ScheduleListOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let base = schedules_collection_path(flow);
        let path = match inputs.enabled {
            Some(en) => format!("{base}?enabled={en}"),
            None => base,
        };
        let reply: ScheduleListReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "schedule_list",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let schedules = reply
            .schedules
            .iter()
            .map(|s| to_value_ref("schedule_list", s))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ScheduleListOutputs {
            server_time_ms: reply.server_time_ms,
            schedules,
        }
        .into())
    }
}

pub fn prepare_schedule_list(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ScheduleListNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.schedule_get ---

#[derive(Debug, NodeValue)]
pub struct ScheduleGetInputs {
    pub schedule_id: String,
    pub flow: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ScheduleGetOutputs {
    pub schedule_id: String,
    pub flow: String,
    pub expr: String,
    pub enabled: bool,
    pub state: String,
    pub next_window_start_ms: Nullable<i64>,
    pub next_window_end_ms: Nullable<i64>,
    pub planned_fire_at_ms: Nullable<i64>,
    pub last_fire_at_ms: Nullable<i64>,
    pub last_run_id: Nullable<String>,
    pub last_session_id: Nullable<String>,
    pub last_turn_id: Nullable<String>,
    pub last_status: Nullable<String>,
    pub last_error: Nullable<String>,
    pub run_count: u64,
    pub schedule: ValueRef,
}

struct ScheduleGetNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ScheduleGetNode {
    type Input = ScheduleGetInputs;
    type Output = ScheduleGetOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.schedule_id, "/schedule_id")?;
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = schedule_item_path(flow, &inputs.schedule_id);
        let info: ScheduleInfo = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "schedule_get",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let schedule = to_value_ref("schedule_get", &info)?;
        Ok(ScheduleGetOutputs {
            schedule_id: info.id,
            flow: info.flow,
            expr: info.expr,
            enabled: info.enabled,
            state: schedule_state_str(info.state),
            next_window_start_ms: nullable(info.next_window_start_ms),
            next_window_end_ms: nullable(info.next_window_end_ms),
            planned_fire_at_ms: nullable(info.planned_fire_at_ms),
            last_fire_at_ms: nullable(info.last_fire_at_ms),
            last_run_id: nullable(info.last_run_id),
            last_session_id: nullable(info.last_session_id),
            last_turn_id: nullable(info.last_turn_id),
            last_status: nullable(info.last_status.map(dispatch_status_str)),
            last_error: nullable(info.last_error),
            run_count: info.run_count,
            schedule,
        }
        .into())
    }
}

pub fn prepare_schedule_get(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ScheduleGetNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.schedule_update ---

#[derive(Debug, NodeValue)]
pub struct ScheduleUpdateInputs {
    pub schedule_id: String,
    pub flow: Option<String>,
    pub name: Option<String>,
    pub expr: Option<String>,
    pub timezone: Option<String>,
    pub enabled: Option<bool>,
    pub inputs: Option<BTreeMap<String, ValueRef>>,
    pub prompt: Option<String>,
    pub session_id: Option<String>,
    pub queue_if_busy: Option<bool>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ScheduleUpdateOutputs {
    pub schedule_id: String,
    pub flow: String,
    pub expr: String,
    pub enabled: bool,
    pub state: String,
    pub next_window_start_ms: Nullable<i64>,
    pub next_window_end_ms: Nullable<i64>,
    pub planned_fire_at_ms: Nullable<i64>,
    pub schedule: ValueRef,
}

struct ScheduleUpdateNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ScheduleUpdateNode {
    type Input = ScheduleUpdateInputs;
    type Output = ScheduleUpdateOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.schedule_id, "/schedule_id")?;
        if let Some(expr) = &inputs.expr {
            ensure!(
                !expr.trim().is_empty(),
                InvalidInputSnafu {
                    path: "/expr",
                    requirement: "a nonblank schedule expression",
                }
            );
        }
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = schedule_item_path(flow, &inputs.schedule_id);
        let json_inputs = encode_inputs_map("schedule_update", inputs.inputs)?;
        let body = UpdateScheduleRequest {
            name: inputs.name,
            expr: inputs.expr,
            timezone: inputs.timezone,
            enabled: inputs.enabled,
            inputs: json_inputs,
            prompt: inputs.prompt,
            session_id: inputs.session_id,
            queue_if_busy: inputs.queue_if_busy,
        };
        let info: ScheduleInfo = self.client.request_with_resolved(
            &resolved,
            JsonRequest {
                method: Method::PATCH,
                path_and_query: &path,
                body: Some(&body),
                operation: "schedule_update",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let schedule = to_value_ref("schedule_update", &info)?;
        Ok(ScheduleUpdateOutputs {
            schedule_id: info.id,
            flow: info.flow,
            expr: info.expr,
            enabled: info.enabled,
            state: schedule_state_str(info.state),
            next_window_start_ms: nullable(info.next_window_start_ms),
            next_window_end_ms: nullable(info.next_window_end_ms),
            planned_fire_at_ms: nullable(info.planned_fire_at_ms),
            schedule,
        }
        .into())
    }
}

pub fn prepare_schedule_update(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ScheduleUpdateNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.schedule_delete ---

#[derive(Debug, NodeValue)]
pub struct ScheduleDeleteInputs {
    pub schedule_id: String,
    pub flow: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ScheduleDeleteOutputs {
    pub schedule_id: String,
    pub removed: bool,
}

struct ScheduleDeleteNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ScheduleDeleteNode {
    type Input = ScheduleDeleteInputs;
    type Output = ScheduleDeleteOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.schedule_id, "/schedule_id")?;
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = schedule_item_path(flow, &inputs.schedule_id);
        let reply: DeleteScheduleReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::DELETE,
                path_and_query: &path,
                body: None,
                operation: "schedule_delete",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        Ok(ScheduleDeleteOutputs {
            schedule_id: reply.id,
            removed: reply.removed,
        }
        .into())
    }
}

pub fn prepare_schedule_delete(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ScheduleDeleteNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

inventory::submit! {
    NodeRegistration { kind: SCHEDULE_CREATE_KIND, factory: NodeFactory::Plain(prepare_schedule_create) }
}
inventory::submit! {
    NodeRegistration { kind: SCHEDULE_LIST_KIND, factory: NodeFactory::Plain(prepare_schedule_list) }
}
inventory::submit! {
    NodeRegistration { kind: SCHEDULE_GET_KIND, factory: NodeFactory::Plain(prepare_schedule_get) }
}
inventory::submit! {
    NodeRegistration { kind: SCHEDULE_UPDATE_KIND, factory: NodeFactory::Plain(prepare_schedule_update) }
}
inventory::submit! {
    NodeRegistration { kind: SCHEDULE_DELETE_KIND, factory: NodeFactory::Plain(prepare_schedule_delete) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{Inputs, NodeRegistry};
    use serde_json::json;

    fn sample_schedule_json(state: &str, last_status: Option<&str>) -> Value {
        json!({
            "id": "sched-1",
            "name": "Morning",
            "flow": "worker",
            "expr": "@daily 09:00..11:00",
            "timezone": "Asia/Shanghai",
            "enabled": state != "paused",
            "state": state,
            "target": { "kind": "workflow", "inputs": { "params.message": "hi" } },
            "created_at_ms": 100,
            "updated_at_ms": 200,
            "next_window_start_ms": 300,
            "next_window_end_ms": 400,
            "planned_fire_at_ms": 350,
            "last_fire_at_ms": 150,
            "last_run_id": "run-1",
            "last_status": last_status,
            "run_count": 2
        })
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

    #[test]
    fn schedule_nodes_exercise_all_routes_states_statuses_and_validation() {
        let registry = NodeRegistry::from_inventory().unwrap();
        let mut ctx = ExecutionContext::default();

        let responses = vec![
            (201, sample_schedule_json("active", None).to_string()),
            (
                200,
                json!({
                    "server_time_ms": 999,
                    "schedules": [sample_schedule_json("active", Some("dispatched"))]
                })
                .to_string(),
            ),
            (
                200,
                json!({ "server_time_ms": 1000, "schedules": [] }).to_string(),
            ),
            (
                200,
                sample_schedule_json("active", Some("dispatched")).to_string(),
            ),
            (
                200,
                sample_schedule_json("paused", Some("queued")).to_string(),
            ),
            (
                200,
                sample_schedule_json("completed", Some("skipped_busy")).to_string(),
            ),
            (
                200,
                sample_schedule_json("expired", Some("missed_window")).to_string(),
            ),
            (
                200,
                sample_schedule_json("active", Some("dispatch_failed")).to_string(),
            ),
            (200, sample_schedule_json("paused", None).to_string()),
            (200, json!({ "id": "sched-1", "removed": true }).to_string()),
        ];
        let (base, handle) = spawn_mock_http(responses);
        let cfg = json!({ "endpoint": base });

        // 1. schedule_create with flow override and inputs map.
        let created = registry
            .get(SCHEDULE_CREATE_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("expr".into(), ValueRef::from("@daily 09:00..11:00")),
                    ("flow".into(), ValueRef::from("worker")),
                    (
                        "inputs".into(),
                        ValueRef::from(json!({"params.message": "hi"})),
                    ),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(created["schedule_id"].as_str(), Some("sched-1"));
        assert_eq!(created["state"].as_str(), Some("active"));
        assert_eq!(created["planned_fire_at_ms"].as_i64(), Some(350));

        // 2. schedule_list without and with `enabled=false` query.
        let listed = registry
            .get(SCHEDULE_LIST_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(Inputs::new(), &mut ctx)
            .unwrap()
            .outputs;
        assert_eq!(listed["server_time_ms"].as_i64(), Some(999));
        assert_eq!(listed["schedules"].as_array().unwrap().len(), 1);

        let listed_filtered = registry
            .get(SCHEDULE_LIST_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("flow".into(), ValueRef::from("worker")),
                    ("enabled".into(), ValueRef::from(false)),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert!(listed_filtered["schedules"].as_array().unwrap().is_empty());

        // 3-7. schedule_get across all state & dispatch status variants.
        for (expected_state, expected_status) in [
            ("active", "dispatched"),
            ("paused", "queued"),
            ("completed", "skipped_busy"),
            ("expired", "missed_window"),
            ("active", "dispatch_failed"),
        ] {
            let got = registry
                .get(SCHEDULE_GET_KIND)
                .unwrap()
                .instantiate(cfg.clone())
                .unwrap()
                .execution
                .as_task_node()
                .unwrap()
                .execute(
                    Inputs::from([("schedule_id".into(), ValueRef::from("sched-1"))]),
                    &mut ctx,
                )
                .unwrap()
                .outputs;
            assert_eq!(got["state"].as_str(), Some(expected_state));
            assert_eq!(got["last_status"].as_str(), Some(expected_status));
            assert_eq!(got["run_count"].as_u64(), Some(2));
        }

        // 8. schedule_update (pause with flow-scoped path and inputs).
        let updated = registry
            .get(SCHEDULE_UPDATE_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([
                    ("schedule_id".into(), ValueRef::from("sched-1")),
                    ("flow".into(), ValueRef::from("worker")),
                    ("enabled".into(), ValueRef::from(false)),
                    ("expr".into(), ValueRef::from("@daily")),
                    ("inputs".into(), ValueRef::from(json!({"a": 1}))),
                ]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(updated["state"].as_str(), Some("paused"));
        assert_eq!(updated["enabled"].as_bool(), Some(false));

        // 9. schedule_delete.
        let deleted = registry
            .get(SCHEDULE_DELETE_KIND)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(
                Inputs::from([("schedule_id".into(), ValueRef::from("sched-1"))]),
                &mut ctx,
            )
            .unwrap()
            .outputs;
        assert_eq!(deleted["removed"].as_bool(), Some(true));

        let seen = handle.join().unwrap();
        assert!(seen[0].starts_with("POST /api/v1/flows/worker/schedules "));
        assert!(seen[1].starts_with("GET /api/v1/schedules "));
        assert!(seen[2].starts_with("GET /api/v1/flows/worker/schedules?enabled=false "));
        assert!(seen[8].starts_with("PATCH /api/v1/flows/worker/schedules/sched-1 "));
        assert!(seen[9].starts_with("DELETE /api/v1/schedules/sched-1 "));

        // Input validation error branches.
        for (kind, inputs) in [
            (
                SCHEDULE_CREATE_KIND,
                Inputs::from([("expr".into(), ValueRef::from("   "))]),
            ),
            (
                SCHEDULE_GET_KIND,
                Inputs::from([("schedule_id".into(), ValueRef::from("../bad"))]),
            ),
            (
                SCHEDULE_UPDATE_KIND,
                Inputs::from([("schedule_id".into(), ValueRef::from("a/b"))]),
            ),
            (
                SCHEDULE_UPDATE_KIND,
                Inputs::from([
                    ("schedule_id".into(), ValueRef::from("sched-1")),
                    ("expr".into(), ValueRef::from("   ")),
                ]),
            ),
            (
                SCHEDULE_DELETE_KIND,
                Inputs::from([("schedule_id".into(), ValueRef::from(""))]),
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
