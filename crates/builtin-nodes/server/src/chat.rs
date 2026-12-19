use crate::{
    DeadlineRangeSnafu, InvalidInputSnafu, JsonRequest, PreparedConfig, ServerClient,
    ServerExecutionError, nullable, to_value_ref, validate_path_segment,
};
use mf_protocol::chat::{
    CreateSessionRequest, DisplayPageReply, SessionInfo, SessionListReply, SessionPhase,
    SessionSnapshot, SubmitTurnReply, SubmitTurnRequest,
};
use mf_runtime::{
    ExecutionContext, NodeBuildError, NodeExecutionError, NodeFactory, NodeMetadata,
    NodeRegistration, NodeValue, Nullable, PreparedNode, TypedNodeResult, TypedTaskNode, ValueRef,
};
use reqwest::Method;
use serde_json::Value;
use snafu::{OptionExt, ensure};
use std::time::{Duration, Instant};

pub const CHAT_LIST_SESSIONS_KIND: &str = "builtin.server.chat_list_sessions";
pub const CHAT_CREATE_SESSION_KIND: &str = "builtin.server.chat_create_session";
pub const CHAT_GET_STATE_KIND: &str = "builtin.server.chat_get_state";
pub const CHAT_SUBMIT_TURN_KIND: &str = "builtin.server.chat_submit_turn";
pub const CHAT_CANCEL_SESSION_KIND: &str = "builtin.server.chat_cancel_session";
pub const CHAT_MESSAGES_KIND: &str = "builtin.server.chat_messages";

const DEFAULT_POLL_INTERVAL_MS: u64 = 100;

fn phase_str(phase: SessionPhase) -> String {
    match phase {
        SessionPhase::Ready => "ready",
        SessionPhase::Running => "running",
        SessionPhase::Stopping => "stopping",
        SessionPhase::Succeeded => "succeeded",
        SessionPhase::Failed => "failed",
        SessionPhase::Cancelled => "cancelled",
        SessionPhase::Unsaved => "unsaved",
    }
    .to_owned()
}

fn default_limit() -> u64 {
    50
}

fn default_range_end() -> i64 {
    50
}

fn sessions_collection_path(flow: Option<&str>) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/sessions"),
        None => "/api/v1/sessions".to_owned(),
    }
}

fn session_item_path(flow: Option<&str>, session_id: &str) -> String {
    match flow {
        Some(flow) => format!("/api/v1/flows/{flow}/sessions/{session_id}"),
        None => format!("/api/v1/sessions/{session_id}"),
    }
}

fn encode_query_component(raw: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("v", raw);
    serializer
        .finish()
        .strip_prefix("v=")
        .unwrap_or_default()
        .to_owned()
}

// --- builtin.server.chat_list_sessions ---

#[derive(Debug, NodeValue)]
pub struct ChatListSessionsInputs {
    pub flow: Option<String>,
    #[value(default)]
    pub archived: bool,
    #[value(default = "default_limit")]
    pub limit: u64,
    pub after: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatListSessionsOutputs {
    pub sessions: Vec<ValueRef>,
    pub next_after: Nullable<String>,
}

struct ChatListSessionsNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatListSessionsNode {
    type Input = ChatListSessionsInputs;
    type Output = ChatListSessionsOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        ensure!(
            (1..=500).contains(&inputs.limit),
            InvalidInputSnafu {
                path: "/limit",
                requirement: "an integer from 1 to 500",
            }
        );
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let base = sessions_collection_path(flow);
        let mut path = format!("{base}?archived={}&limit={}", inputs.archived, inputs.limit);
        if let Some(after) = &inputs.after {
            path.push_str("&after=");
            path.push_str(&encode_query_component(after));
        }
        let reply: SessionListReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "chat_list_sessions",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let sessions = reply
            .sessions
            .iter()
            .map(|s| to_value_ref("chat_list_sessions", s))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ChatListSessionsOutputs {
            sessions,
            next_after: nullable(reply.next_after),
        }
        .into())
    }
}

pub fn prepare_chat_list_sessions(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatListSessionsNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.chat_create_session ---

#[derive(Debug, NodeValue)]
pub struct ChatCreateSessionInputs {
    pub flow: Option<String>,
    pub title: Option<String>,
    pub prompt_title: Option<String>,
    pub max_title_chars: Option<u64>,
    pub system: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatCreateSessionOutputs {
    pub session_id: String,
    pub session: ValueRef,
}

struct ChatCreateSessionNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatCreateSessionNode {
    type Input = ChatCreateSessionInputs;
    type Output = ChatCreateSessionOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        let max_title_chars = inputs
            .max_title_chars
            .map(|v| {
                usize::try_from(v)
                    .ok()
                    .filter(|&n| n > 0)
                    .context(InvalidInputSnafu {
                        path: "/max_title_chars",
                        requirement: "a positive integer",
                    })
            })
            .transpose()?;
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = sessions_collection_path(flow);
        let body = CreateSessionRequest {
            title: inputs.title,
            prompt_title: inputs.prompt_title,
            max_title_chars,
            system: inputs.system,
        };
        let session: SessionInfo = self.client.request_with_resolved(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: Some(&body),
                operation: "chat_create_session",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let session_value = to_value_ref("chat_create_session", &session)?;
        Ok(ChatCreateSessionOutputs {
            session_id: session.id,
            session: session_value,
        }
        .into())
    }
}

pub fn prepare_chat_create_session(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatCreateSessionNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.chat_get_state ---

#[derive(Debug, NodeValue)]
pub struct ChatGetStateInputs {
    pub session_id: String,
    pub flow: Option<String>,
    #[value(default)]
    pub wait: bool,
    pub poll_interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatGetStateOutputs {
    pub session_id: String,
    pub phase: String,
    pub running: bool,
    pub succeeded: bool,
    pub revision: u64,
    pub context_revision: i64,
    pub snapshot: ValueRef,
}

struct ChatGetStateNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatGetStateNode {
    type Input = ChatGetStateInputs;
    type Output = ChatGetStateOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.session_id, "/session_id")?;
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
        let state_path = format!("{}/state", session_item_path(flow, &inputs.session_id));
        let timeout_ms = resolved.timeout_ms(inputs.wait, inputs.timeout_ms)?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(timeout_ms))
            .context(DeadlineRangeSnafu)?;

        let snap: SessionSnapshot = self.client.execute_with_deadline(
            deadline,
            timeout_ms,
            "chat_get_state",
            context,
            async {
                if inputs.wait {
                    let poll_interval = Duration::from_millis(poll_interval_ms);
                    loop {
                        let snap: SessionSnapshot = self
                            .client
                            .send_json_async::<(), _>(
                                &resolved,
                                Method::GET,
                                &state_path,
                                None,
                                "chat_get_state",
                            )
                            .await?;
                        if !snap.phase.running() {
                            return Ok::<_, ServerExecutionError>(snap);
                        }
                        tokio::time::sleep(poll_interval).await;
                    }
                } else {
                    self.client
                        .send_json_async::<(), _>(
                            &resolved,
                            Method::GET,
                            &state_path,
                            None,
                            "chat_get_state",
                        )
                        .await
                }
            },
        )?;
        let snapshot = to_value_ref("chat_get_state", &snap)?;
        Ok(ChatGetStateOutputs {
            session_id: snap.session.id,
            phase: phase_str(snap.phase),
            running: snap.phase.running(),
            succeeded: matches!(snap.phase, SessionPhase::Ready | SessionPhase::Succeeded),
            revision: snap.revision,
            context_revision: snap.session.context_revision,
            snapshot,
        }
        .into())
    }
}

pub fn prepare_chat_get_state(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatGetStateNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.chat_submit_turn ---

#[derive(Debug, NodeValue)]
pub struct ChatSubmitTurnInputs {
    pub session_id: String,
    pub prompt: String,
    pub flow: Option<String>,
    pub expected_revision: Option<u64>,
    #[value(default)]
    pub queue_if_busy: bool,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatSubmitTurnOutputs {
    pub session_id: String,
    pub kind: String,
    pub turn_id: Nullable<String>,
    pub call_id: Nullable<String>,
    pub queued_id: Nullable<u64>,
    pub snapshot: ValueRef,
}

struct ChatSubmitTurnNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatSubmitTurnNode {
    type Input = ChatSubmitTurnInputs;
    type Output = ChatSubmitTurnOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.session_id, "/session_id")?;
        ensure!(
            !inputs.prompt.trim().is_empty(),
            InvalidInputSnafu {
                path: "/prompt",
                requirement: "nonblank text",
            }
        );
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = format!("{}/turns", session_item_path(flow, &inputs.session_id));
        let body = SubmitTurnRequest {
            prompt: inputs.prompt,
            expected_revision: inputs.expected_revision,
            queue_if_busy: inputs.queue_if_busy,
            client_id: None,
        };
        let reply: SubmitTurnReply = self.client.request_with_resolved(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: Some(&body),
                operation: "chat_submit_turn",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        match reply {
            SubmitTurnReply::Started {
                invocation,
                snapshot,
            } => {
                let snap_val = to_value_ref("chat_submit_turn", &snapshot)?;
                Ok(ChatSubmitTurnOutputs {
                    session_id: invocation.session_id,
                    kind: "started".to_owned(),
                    turn_id: Nullable::Value(invocation.turn_id),
                    call_id: Nullable::Value(invocation.call_id),
                    queued_id: Nullable::Null,
                    snapshot: snap_val,
                }
                .into())
            }
            SubmitTurnReply::Queued { id, snapshot } => {
                let session_id = snapshot.session.id.clone();
                let snap_val = to_value_ref("chat_submit_turn", &snapshot)?;
                Ok(ChatSubmitTurnOutputs {
                    session_id,
                    kind: "queued".to_owned(),
                    turn_id: Nullable::Null,
                    call_id: Nullable::Null,
                    queued_id: Nullable::Value(id),
                    snapshot: snap_val,
                }
                .into())
            }
        }
    }
}

pub fn prepare_chat_submit_turn(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatSubmitTurnNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.chat_cancel_session ---

#[derive(Debug, NodeValue)]
pub struct ChatCancelSessionInputs {
    pub session_id: String,
    pub flow: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatCancelSessionOutputs {
    pub session_id: String,
    pub phase: String,
    pub snapshot: ValueRef,
}

struct ChatCancelSessionNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatCancelSessionNode {
    type Input = ChatCancelSessionInputs;
    type Output = ChatCancelSessionOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.session_id, "/session_id")?;
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = format!("{}/cancel", session_item_path(flow, &inputs.session_id));
        let snap: SessionSnapshot = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::POST,
                path_and_query: &path,
                body: None,
                operation: "chat_cancel_session",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let snapshot = to_value_ref("chat_cancel_session", &snap)?;
        Ok(ChatCancelSessionOutputs {
            session_id: snap.session.id,
            phase: phase_str(snap.phase),
            snapshot,
        }
        .into())
    }
}

pub fn prepare_chat_cancel_session(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatCancelSessionNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

// --- builtin.server.chat_messages ---

#[derive(Debug, NodeValue)]
pub struct ChatMessagesInputs {
    pub session_id: String,
    pub flow: Option<String>,
    #[value(default)]
    pub start: i64,
    #[value(default = "default_range_end")]
    pub end: i64,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, NodeValue)]
pub struct ChatMessagesOutputs {
    pub session_id: String,
    pub range_start: i64,
    pub range_end: i64,
    pub next_sequence: i64,
    pub messages: Vec<ValueRef>,
}

struct ChatMessagesNode {
    config: PreparedConfig,
    client: ServerClient,
}

impl TypedTaskNode for ChatMessagesNode {
    type Input = ChatMessagesInputs;
    type Output = ChatMessagesOutputs;

    fn execute(
        &self,
        inputs: Self::Input,
        context: &mut ExecutionContext,
    ) -> Result<TypedNodeResult<Self::Output>, NodeExecutionError> {
        validate_path_segment(&inputs.session_id, "/session_id")?;
        ensure!(
            inputs.start >= 0 && inputs.end >= inputs.start,
            InvalidInputSnafu {
                path: "/end",
                requirement: "start >= 0 and end >= start",
            }
        );
        let resolved = self.client.resolve_config(&self.config, context)?;
        let flow = resolved.resolve_flow(inputs.flow.as_deref())?;
        let path = format!(
            "{}/messages?start={}&end={}",
            session_item_path(flow, &inputs.session_id),
            inputs.start,
            inputs.end
        );
        let page: DisplayPageReply = self.client.request_with_resolved::<(), _>(
            &resolved,
            JsonRequest {
                method: Method::GET,
                path_and_query: &path,
                body: None,
                operation: "chat_messages",
                timeout_ms: inputs.timeout_ms,
            },
            context,
        )?;
        let messages = page
            .messages
            .iter()
            .map(|m| to_value_ref("chat_messages", m))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ChatMessagesOutputs {
            session_id: inputs.session_id,
            range_start: page.range_start,
            range_end: page.range_end,
            next_sequence: page.next_sequence,
            messages,
        }
        .into())
    }
}

pub fn prepare_chat_messages(value: Value) -> Result<PreparedNode, NodeBuildError> {
    let config = PreparedConfig::parse(value)?;
    let metadata = NodeMetadata {
        context_references: config.references(),
        ..Default::default()
    };
    PreparedNode::typed_task(
        ChatMessagesNode {
            config,
            client: ServerClient::default(),
        },
        metadata,
    )
}

inventory::submit! {
    NodeRegistration { kind: CHAT_LIST_SESSIONS_KIND, factory: NodeFactory::Plain(prepare_chat_list_sessions) }
}
inventory::submit! {
    NodeRegistration { kind: CHAT_CREATE_SESSION_KIND, factory: NodeFactory::Plain(prepare_chat_create_session) }
}
inventory::submit! {
    NodeRegistration { kind: CHAT_GET_STATE_KIND, factory: NodeFactory::Plain(prepare_chat_get_state) }
}
inventory::submit! {
    NodeRegistration { kind: CHAT_SUBMIT_TURN_KIND, factory: NodeFactory::Plain(prepare_chat_submit_turn) }
}
inventory::submit! {
    NodeRegistration { kind: CHAT_CANCEL_SESSION_KIND, factory: NodeFactory::Plain(prepare_chat_cancel_session) }
}
inventory::submit! {
    NodeRegistration { kind: CHAT_MESSAGES_KIND, factory: NodeFactory::Plain(prepare_chat_messages) }
}
