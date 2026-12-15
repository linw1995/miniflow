//! Nested sub-agent event protocol, unified session-tree SQLite persistence, and lazy replay.
//!
//! Each sub-agent run is stored as a child `sessions` row linked to its parent session and root
//! turn (`root_session_id`, `root_turn_id`, `parent_session_id`, `call_path_key`, `duration_ms`),
//! reusing the existing `turns`, `messages`, `model_calls`, `preview_segments`/`preview_chunks`,
//! and `usage_facts` structures with zero extra tables while keeping the parent session's
//! conversation context strictly isolated by `session_id`.

use crate::{
    CallUsage, ChatDatabase, ChatError, ChatMessage, Invocation, PreviewFragment, PreviewPart,
    TextDelta, ToolCallDelta, ToolOutputContext, ToolOutputUpdate,
    display::{
        self, Message as DisplayMessage, Reader, Text, Tool as DisplayTool, ToolCallPreview,
    },
    error::*,
    schema::{messages, model_calls, sessions, turns},
    session, storage,
};
use diesel::{
    dsl::sql,
    prelude::*,
    sql_types::{BigInt, Nullable, Text as SqlText},
};
use mf_runtime::{NodeEnum, NodeValue};
use serde::{Deserialize, Serialize};
use snafu::{OptionExt, ResultExt, ensure};
use std::{collections::BTreeMap, ops::Range, path::PathBuf, sync::Arc};
use uuid::Uuid;

pub const MAX_CALL_PATH_DEPTH: usize = 16;
const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;
pub const SUBAGENT_PURPOSE: &str = "subagent";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, NodeValue)]
pub struct AgentCallFrame {
    pub model_call_id: String,
    pub tool_call_id: String,
    pub name: String,
}

impl AgentCallFrame {
    pub fn validate(&self) -> Result<(), ChatError> {
        ensure!(
            !self.model_call_id.trim().is_empty()
                && !self.tool_call_id.trim().is_empty()
                && !self.name.trim().is_empty(),
            InvalidSnafu {
                field: "agent_event call_path frame",
                reason: "requires nonblank model_call_id, tool_call_id, and name"
            }
        );
        Ok(())
    }
}

pub fn call_path_key(call_path: &[AgentCallFrame]) -> Result<String, ChatError> {
    serde_json::to_string(call_path).context(JsonSnafu)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct SubAgentRunStarted {
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct SubAgentRunFinished {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct SubAgentMessageCommitted {
    pub message: ChatMessage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct SubAgentUsageRecorded {
    pub usage: CallUsage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeEnum)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[value(tag = "kind")]
pub enum SubAgentEvent {
    #[value(rename = "run_started")]
    RunStarted { data: SubAgentRunStarted },
    #[value(rename = "text")]
    Text { delta: TextDelta },
    #[value(rename = "tool_call")]
    ToolCall { delta: ToolCallDelta },
    #[value(rename = "tool_output")]
    ToolOutput { delta: ToolOutputUpdate },
    #[value(rename = "message")]
    Message { data: SubAgentMessageCommitted },
    #[value(rename = "usage")]
    Usage { data: SubAgentUsageRecorded },
    #[value(rename = "run_finished")]
    RunFinished { data: SubAgentRunFinished },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct SubAgentEventEnvelope {
    pub call_path: Vec<AgentCallFrame>,
    pub event: SubAgentEvent,
}

impl SubAgentEventEnvelope {
    pub fn validate(&self) -> Result<(), ChatError> {
        ensure!(
            !self.call_path.is_empty() && self.call_path.len() <= MAX_CALL_PATH_DEPTH,
            InvalidSnafu {
                field: "agent_event stream",
                reason: "requires a non-empty call_path within the nesting depth limit"
            }
        );
        for frame in &self.call_path {
            frame.validate()?;
        }
        match &self.event {
            SubAgentEvent::RunStarted { data } => ensure!(
                !data.agent_name.trim().is_empty(),
                InvalidSnafu {
                    field: "agent_event run_started",
                    reason: "requires a nonblank agent_name"
                }
            ),
            SubAgentEvent::Text { delta } => ensure!(
                !delta.text.is_empty() && !delta.model_call_id.trim().is_empty(),
                InvalidSnafu {
                    field: "agent_event text",
                    reason: "requires nonempty text and a model call identity"
                }
            ),
            SubAgentEvent::ToolCall { delta } => ensure!(
                !delta.model_call_id.trim().is_empty()
                    && (!delta.arguments.is_empty()
                        || [&delta.id, &delta.name]
                            .into_iter()
                            .flatten()
                            .any(|hint| !hint.trim().is_empty())),
                InvalidSnafu {
                    field: "agent_event tool_call",
                    reason: "requires a model call identity and an argument fragment or wire hint"
                }
            ),
            SubAgentEvent::ToolOutput { delta } => ensure!(
                [
                    &delta.context.model_call_id,
                    &delta.context.tool_call_id,
                    &delta.context.name,
                ]
                .into_iter()
                .all(|s| !s.trim().is_empty())
                    && (1..=MAX_TOOL_OUTPUT_BYTES).contains(&delta.value.len()),
                InvalidSnafu {
                    field: "agent_event tool_output",
                    reason: "requires model and tool identities and a nonempty snapshot up to 16 KiB"
                }
            ),
            SubAgentEvent::Message { .. } => {}
            SubAgentEvent::Usage { data } => {
                crate::turn::validate_usages(std::slice::from_ref(&data.usage))?;
            }
            SubAgentEvent::RunFinished { data } => {
                ensure!(
                    matches!(
                        data.status.as_str(),
                        "succeeded" | "failed" | "cancelled" | "interrupted"
                    ),
                    InvalidSnafu {
                        field: "agent_event run_finished",
                        reason: "status must be succeeded, failed, cancelled, or interrupted"
                    }
                );
                ensure!(
                    data.duration_ms.is_none_or(|d| d >= 0),
                    InvalidSnafu {
                        field: "agent_event run_finished",
                        reason: "duration_ms must be non-negative"
                    }
                );
            }
        }
        Ok(())
    }
}

/// Lightweight persisted metadata for one sub-agent run within a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRunSummary {
    pub id: String,
    pub turn_id: String,
    pub parent_run_id: Option<String>,
    pub parent_model_call_id: String,
    pub parent_tool_call_id: String,
    pub agent_name: String,
    pub model: Option<String>,
    pub depth: i64,
    pub state: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
    pub message_count: i64,
    pub assistant_rounds: i64,
    pub tool_call_count: i64,
    pub child_run_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub llm_calls: i64,
}

/// Aggregate sub-agent counts for a turn footer without polluting root conversation throughput.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubAgentTurnSummary {
    pub runs: usize,
    pub total_tokens: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub llm_calls: i64,
}

impl SubAgentTurnSummary {
    pub fn from_runs(runs: &[AgentRunSummary]) -> Self {
        let mut summary = Self {
            runs: runs.len(),
            ..Self::default()
        };
        for run in runs {
            summary.total_tokens = summary.total_tokens.saturating_add(run.total_tokens);
            summary.input_tokens = summary.input_tokens.saturating_add(run.input_tokens);
            summary.output_tokens = summary.output_tokens.saturating_add(run.output_tokens);
            summary.llm_calls = summary.llm_calls.saturating_add(run.llm_calls);
        }
        summary
    }
}

/// Unfinished draft fragment inside a sub-agent run (for interrupted/failed runs).
#[derive(Clone, Debug)]
pub struct AgentRunDraft {
    pub model_call_id: String,
    pub text: Text,
    pub tool: Option<ToolCallPreview>,
    pub output: Option<ToolOutputContext>,
}

/// One indexed message inside a sub-agent run; body and tool arguments load lazily.
#[derive(Debug)]
pub struct AgentRunRecord {
    pub id: Arc<str>,
    pub run_id: String,
    pub sequence: i64,
    pub message: DisplayMessage,
}

/// One loaded page of a sub-agent's persisted transcript plus its direct child runs.
#[derive(Debug)]
pub struct AgentRunPage {
    pub run: AgentRunSummary,
    pub range: Range<i64>,
    pub messages: Vec<AgentRunRecord>,
    pub children: Vec<AgentRunSummary>,
    pub unfinished: Vec<AgentRunDraft>,
    pub usages: Vec<CallUsage>,
}

/// Incrementally persists `SubAgentEventEnvelope` records for one active conversation turn.
/// Opens its SQLite connection lazily on the first sub-agent event so single-agent turns pay
/// zero overhead.
pub(crate) struct SubAgentRecorder {
    database_path: PathBuf,
    invocation: Invocation,
    connection: Option<SqliteConnection>,
    profile: Option<String>,
}

impl SubAgentRecorder {
    pub fn new(database_path: impl Into<PathBuf>, invocation: Invocation) -> Self {
        Self {
            database_path: database_path.into(),
            invocation,
            connection: None,
            profile: None,
        }
    }

    pub fn record(&mut self, envelope: &SubAgentEventEnvelope) -> Result<(), ChatError> {
        envelope.validate()?;
        if self.connection.is_none() {
            self.connection = Some(storage::connect(&self.database_path)?);
        }
        let conn = self.connection.as_mut().expect("connection opened");
        let inv = &self.invocation;
        let cached_profile = &mut self.profile;
        conn.immediate_transaction(|conn| record_in_tx(conn, inv, cached_profile, envelope))
    }
}

fn record_in_tx(
    conn: &mut SqliteConnection,
    inv: &Invocation,
    cached_profile: &mut Option<String>,
    envelope: &SubAgentEventEnvelope,
) -> Result<(), ChatError> {
    let profile = if let Some(profile) = cached_profile.as_deref() {
        let active = model_calls::table
            .inner_join(turns::table)
            .filter(model_calls::id.eq(&inv.call_id))
            .filter(model_calls::session_id.eq(&inv.session_id))
            .filter(model_calls::purpose.eq("conversation"))
            .filter(model_calls::state.eq("running"))
            .filter(turns::id.eq(&inv.turn_id))
            .filter(turns::session_id.eq(&inv.session_id))
            .filter(turns::state.eq("running"));
        ensure!(
            diesel::select(diesel::dsl::exists(active))
                .get_result::<bool>(conn)
                .context(DatabaseSnafu {
                    operation: "check subagent ownership"
                })?,
            ConflictSnafu { id: &inv.call_id }
        );
        profile.to_owned()
    } else {
        let profile = model_calls::table
            .inner_join(turns::table)
            .filter(model_calls::id.eq(&inv.call_id))
            .filter(model_calls::session_id.eq(&inv.session_id))
            .filter(model_calls::purpose.eq("conversation"))
            .filter(model_calls::state.eq("running"))
            .filter(turns::id.eq(&inv.turn_id))
            .filter(turns::session_id.eq(&inv.session_id))
            .filter(turns::state.eq("running"))
            .select(model_calls::profile)
            .first::<String>(conn)
            .optional()
            .context(DatabaseSnafu {
                operation: "load subagent owner profile",
            })?
            .context(ConflictSnafu { id: &inv.call_id })?;
        *cached_profile = Some(profile.clone());
        profile
    };

    let now = session::now()?;
    let run_id = ensure_run_chain(conn, inv, &profile, &envelope.call_path, now)?;

    match &envelope.event {
        SubAgentEvent::RunStarted { data } => {
            let started_at = data.started_at.unwrap_or(now);
            diesel::update(sessions::table.find(&run_id))
                .set((
                    sessions::title.eq(&data.agent_name),
                    sessions::created_at.eq(started_at),
                    sessions::updated_at.eq(now),
                    sessions::duration_ms.eq(None::<i64>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "update subagent session start",
                })?;
            diesel::update(turns::table.find(&run_id))
                .set((
                    turns::state.eq("running"),
                    turns::created_at.eq(started_at),
                    turns::finished_at.eq(None::<i64>),
                    turns::error.eq(None::<String>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "update subagent turn start",
                })?;
            diesel::update(model_calls::table.find(&run_id))
                .set((
                    model_calls::model.eq(data.model.as_deref()),
                    model_calls::state.eq("running"),
                    model_calls::started_at.eq(Some(started_at)),
                    model_calls::finished_at.eq(None::<i64>),
                    model_calls::error.eq(None::<String>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "update subagent call start",
                })?;
        }
        SubAgentEvent::Text { delta } => {
            display::drafts::append_turn_fragment(
                conn,
                &run_id,
                &PreviewFragment {
                    model_call_id: &delta.model_call_id,
                    part: PreviewPart::Text,
                    tool_id: None,
                    name: None,
                    body: &delta.text,
                },
            )?;
        }
        SubAgentEvent::ToolCall { delta } => {
            display::drafts::append_turn_fragment(
                conn,
                &run_id,
                &PreviewFragment {
                    model_call_id: &delta.model_call_id,
                    part: PreviewPart::Arguments(delta.index),
                    tool_id: delta.id.as_deref(),
                    name: delta.name.as_deref(),
                    body: &delta.arguments,
                },
            )?;
        }
        SubAgentEvent::ToolOutput { delta } => {
            display::drafts::append_turn_fragment(
                conn,
                &run_id,
                &PreviewFragment {
                    model_call_id: &delta.context.model_call_id,
                    part: PreviewPart::Output(&delta.context.tool_call_id),
                    tool_id: Some(&delta.context.tool_call_id),
                    name: Some(&delta.context.name),
                    body: &delta.value,
                },
            )?;
        }
        SubAgentEvent::Message { data } => {
            let next_seq = sessions::table
                .find(&run_id)
                .select(sessions::next_sequence)
                .first::<i64>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent message sequence",
                })?;
            let payload = serde_json::to_string(&data.message).context(JsonSnafu)?;
            diesel::insert_into(messages::table)
                .values((
                    messages::id.eq(Uuid::new_v4().to_string()),
                    messages::session_id.eq(&run_id),
                    messages::turn_id.eq(&run_id),
                    messages::sequence.eq(next_seq),
                    messages::payload.eq(payload),
                    messages::created_at.eq(now),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "insert subagent message",
                })?;
            diesel::update(sessions::table.find(&run_id))
                .set((
                    sessions::next_sequence.eq(next_seq + 1),
                    sessions::updated_at.eq(now),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "advance subagent message sequence",
                })?;
            // A committed assistant or tool result supersedes live drafts for this run's round.
            clear_run_drafts(conn, &run_id)?;
        }
        SubAgentEvent::Usage { data } => {
            let mut usage = data.usage.clone();
            let usage_profile = usage
                .attribution
                .as_ref()
                .and_then(|a| a.profile.clone())
                .unwrap_or_else(|| profile.clone());
            usage.attribution = Some(mfn_llm::UsageAttribution {
                purpose: Some(SUBAGENT_PURPOSE.to_owned()),
                profile: Some(usage_profile),
            });
            usage.started_at = usage.started_at.or(Some(now));
            if let Some(map) = usage.usage.as_mut()
                && !map.contains_key("total_tokens")
                && let (Some(&input), Some(&output)) =
                    (map.get("input_tokens"), map.get("output_tokens"))
                && let Some(total) = input.checked_add(output)
            {
                map.insert("total_tokens".into(), total);
            }

            let raw = model_calls::table
                .find(&run_id)
                .select(model_calls::usages)
                .first::<Option<String>>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent usages",
                })?;
            let mut usages: Vec<CallUsage> = match raw.as_deref() {
                Some(json) => serde_json::from_str(json).context(JsonSnafu)?,
                None => Vec::new(),
            };
            let model_name = usage.model.clone();
            upsert_usage(&mut usages, usage);
            let encoded = serde_json::to_string(&usages).context(JsonSnafu)?;
            diesel::update(model_calls::table.find(&run_id))
                .set(model_calls::usages.eq(Some(encoded)))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "update subagent usages",
                })?;
            diesel::update(
                model_calls::table
                    .filter(model_calls::id.eq(&run_id))
                    .filter(model_calls::model.is_null()),
            )
            .set(model_calls::model.eq(Some(&model_name)))
            .execute(conn)
            .context(DatabaseSnafu {
                operation: "update subagent model from usage",
            })?;
        }
        SubAgentEvent::RunFinished { data } => {
            let finished_at = data.finished_at.unwrap_or(now);
            let started_at = turns::table
                .find(&run_id)
                .select(turns::created_at)
                .first::<i64>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent start timestamp",
                })?;
            let duration_ms = data
                .duration_ms
                .or_else(|| Some((finished_at - started_at).max(0)));
            diesel::update(sessions::table.find(&run_id))
                .set((
                    sessions::duration_ms.eq(duration_ms),
                    sessions::updated_at.eq(now),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "finish subagent session",
                })?;
            diesel::update(turns::table.find(&run_id))
                .set((
                    turns::state.eq(&data.status),
                    turns::finished_at.eq(Some(finished_at)),
                    turns::error.eq(data.error.as_deref()),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "finish subagent turn",
                })?;
            diesel::update(model_calls::table.find(&run_id))
                .set((
                    model_calls::state.eq(&data.status),
                    model_calls::finished_at.eq(Some(finished_at)),
                    model_calls::error.eq(data.error.as_deref()),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "finish subagent call",
                })?;
            if data.status == "succeeded" {
                clear_run_drafts(conn, &run_id)?;
            }
        }
    }

    Ok(())
}

fn upsert_usage(usages: &mut Vec<CallUsage>, incoming: CallUsage) {
    if let Some(existing) = usages.iter_mut().find(|u| u.call_id == incoming.call_id) {
        existing.model = incoming.model;
        if incoming.started_at.is_some() {
            existing.started_at = incoming.started_at;
        }
        if incoming.usage.is_some() {
            existing.usage = incoming.usage;
        }
        if incoming.timing.is_some() {
            existing.timing = incoming.timing;
        }
        existing.error = incoming.error;
        existing.attribution = incoming.attribution;
    } else {
        usages.push(incoming);
    }
}

fn clear_run_drafts(conn: &mut SqliteConnection, run_id: &str) -> Result<(), ChatError> {
    diesel::sql_query("DELETE FROM preview_segments WHERE turn_id = ?")
        .bind::<SqlText, _>(run_id)
        .execute(conn)
        .context(DatabaseSnafu {
            operation: "clear settled subagent drafts",
        })?;
    Ok(())
}

fn ensure_run_chain(
    conn: &mut SqliteConnection,
    inv: &Invocation,
    profile: &str,
    call_path: &[AgentCallFrame],
    now: i64,
) -> Result<String, ChatError> {
    let mut parent_session_id = inv.session_id.clone();
    for depth in 1..=call_path.len() {
        let prefix = &call_path[..depth];
        let frame = &prefix[depth - 1];
        let path_key = call_path_key(prefix)?;
        let existing = sessions::table
            .filter(sessions::root_turn_id.eq(&inv.turn_id))
            .filter(sessions::call_path_key.eq(&path_key))
            .select(sessions::id)
            .first::<String>(conn)
            .optional()
            .context(DatabaseSnafu {
                operation: "lookup subagent session",
            })?;
        let run_id = if let Some(id) = existing {
            id
        } else {
            let id = Uuid::new_v4().to_string();
            diesel::insert_into(sessions::table)
                .values((
                    sessions::id.eq(&id),
                    sessions::title.eq(&frame.name),
                    sessions::title_source.eq("manual"),
                    sessions::title_revision.eq(0_i64),
                    sessions::profile.eq(profile),
                    sessions::system.eq(None::<String>),
                    sessions::archived.eq(false),
                    sessions::next_sequence.eq(0_i64),
                    sessions::created_at.eq(now),
                    sessions::updated_at.eq(now),
                    sessions::context_revision.eq(0_i64),
                    sessions::root_session_id.eq(Some(&inv.session_id)),
                    sessions::root_turn_id.eq(Some(&inv.turn_id)),
                    sessions::parent_session_id.eq(Some(&parent_session_id)),
                    sessions::call_path_key.eq(Some(&path_key)),
                    sessions::duration_ms.eq(None::<i64>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "create subagent session",
                })?;
            diesel::insert_into(turns::table)
                .values((
                    turns::id.eq(&id),
                    turns::session_id.eq(&id),
                    turns::retry_of.eq(None::<String>),
                    turns::sequence.eq(0_i64),
                    turns::state.eq("running"),
                    turns::created_at.eq(now),
                    turns::finished_at.eq(None::<i64>),
                    turns::error.eq(None::<String>),
                    turns::context_revision.eq(0_i64),
                    turns::result_alternatives.eq(None::<String>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "create subagent turn",
                })?;
            diesel::insert_into(model_calls::table)
                .values((
                    model_calls::id.eq(&id),
                    model_calls::session_id.eq(&id),
                    model_calls::turn_id.eq(Some(&id)),
                    model_calls::purpose.eq("conversation"),
                    model_calls::profile.eq(profile),
                    model_calls::model.eq(None::<String>),
                    model_calls::state.eq("running"),
                    model_calls::started_at.eq(Some(now)),
                    model_calls::usages.eq(Some("[]")),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "create subagent call",
                })?;
            id
        };
        parent_session_id = run_id;
    }
    Ok(parent_session_id)
}

/// Settles any still-running sub-agent child sessions when their root turn settles.
pub(crate) fn settle_turn_runs(
    conn: &mut SqliteConnection,
    turn_id: &str,
    terminal_state: &str,
    timestamp: i64,
    error: Option<&str>,
) -> Result<(), ChatError> {
    let run_state = match terminal_state {
        "succeeded" => "succeeded",
        "cancelled" => "cancelled",
        "interrupted" => "interrupted",
        _ => "failed",
    };
    diesel::sql_query(
        "UPDATE turns
         SET state = ?,
             finished_at = COALESCE(finished_at, ?),
             error = COALESCE(error, ?)
         WHERE id IN (SELECT id FROM sessions WHERE root_turn_id = ?) AND state = 'running'",
    )
    .bind::<SqlText, _>(run_state)
    .bind::<BigInt, _>(timestamp)
    .bind::<Nullable<SqlText>, _>(error)
    .bind::<SqlText, _>(turn_id)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "settle running subagent turns",
    })?;
    diesel::sql_query(
        "UPDATE model_calls
         SET state = ?,
             finished_at = COALESCE(finished_at, ?),
             error = COALESCE(error, ?)
         WHERE id IN (SELECT id FROM sessions WHERE root_turn_id = ?) AND state = 'running'",
    )
    .bind::<SqlText, _>(run_state)
    .bind::<BigInt, _>(timestamp)
    .bind::<Nullable<SqlText>, _>(error)
    .bind::<SqlText, _>(turn_id)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "settle running subagent calls",
    })?;
    diesel::sql_query(
        "UPDATE sessions
         SET duration_ms = COALESCE(duration_ms, MAX(0, ? - created_at)),
             updated_at = ?
         WHERE root_turn_id = ? AND duration_ms IS NULL",
    )
    .bind::<BigInt, _>(timestamp)
    .bind::<BigInt, _>(timestamp)
    .bind::<SqlText, _>(turn_id)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "settle subagent session durations",
    })?;
    if terminal_state == "succeeded" {
        diesel::sql_query(
            "DELETE FROM preview_segments
             WHERE turn_id IN (
                 SELECT s.id FROM sessions s
                 JOIN turns t ON t.id = s.id
                 WHERE s.root_turn_id = ? AND t.state = 'succeeded'
             )",
        )
        .bind::<SqlText, _>(turn_id)
        .execute(conn)
        .context(DatabaseSnafu {
            operation: "clear settled subagent drafts",
        })?;
    }
    Ok(())
}

#[derive(QueryableByName)]
struct SummaryRow {
    #[diesel(sql_type = SqlText)]
    id: String,
    #[diesel(sql_type = SqlText)]
    turn_id: String,
    #[diesel(sql_type = Nullable<SqlText>)]
    parent_run_id: Option<String>,
    #[diesel(sql_type = SqlText)]
    parent_model_call_id: String,
    #[diesel(sql_type = SqlText)]
    parent_tool_call_id: String,
    #[diesel(sql_type = SqlText)]
    agent_name: String,
    #[diesel(sql_type = Nullable<SqlText>)]
    model: Option<String>,
    #[diesel(sql_type = BigInt)]
    depth: i64,
    #[diesel(sql_type = SqlText)]
    state: String,
    #[diesel(sql_type = BigInt)]
    started_at: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    finished_at: Option<i64>,
    #[diesel(sql_type = Nullable<BigInt>)]
    duration_ms: Option<i64>,
    #[diesel(sql_type = Nullable<SqlText>)]
    error: Option<String>,
    #[diesel(sql_type = BigInt)]
    message_count: i64,
    #[diesel(sql_type = BigInt)]
    assistant_rounds: i64,
    #[diesel(sql_type = BigInt)]
    tool_call_count: i64,
    #[diesel(sql_type = BigInt)]
    child_run_count: i64,
    #[diesel(sql_type = BigInt)]
    input_tokens: i64,
    #[diesel(sql_type = BigInt)]
    output_tokens: i64,
    #[diesel(sql_type = BigInt)]
    total_tokens: i64,
    #[diesel(sql_type = BigInt)]
    llm_calls: i64,
}

impl From<SummaryRow> for AgentRunSummary {
    fn from(row: SummaryRow) -> Self {
        Self {
            id: row.id,
            turn_id: row.turn_id,
            parent_run_id: row.parent_run_id,
            parent_model_call_id: row.parent_model_call_id,
            parent_tool_call_id: row.parent_tool_call_id,
            agent_name: row.agent_name,
            model: row.model,
            depth: row.depth,
            state: row.state,
            started_at: row.started_at,
            finished_at: row.finished_at,
            duration_ms: row.duration_ms,
            error: row.error,
            message_count: row.message_count,
            assistant_rounds: row.assistant_rounds,
            tool_call_count: row.tool_call_count,
            child_run_count: row.child_run_count,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            total_tokens: row.total_tokens,
            llm_calls: row.llm_calls,
        }
    }
}

const SUMMARY_SELECT: &str = "
SELECT
    s.id,
    s.root_turn_id AS turn_id,
    CASE WHEN json_array_length(s.call_path_key) > 1 THEN s.parent_session_id ELSE NULL END AS parent_run_id,
    s.call_path_key ->> '$[#-1].model_call_id' AS parent_model_call_id,
    s.call_path_key ->> '$[#-1].tool_call_id' AS parent_tool_call_id,
    s.title AS agent_name,
    c.model,
    json_array_length(s.call_path_key) AS depth,
    t.state,
    t.created_at AS started_at,
    t.finished_at,
    COALESCE(
        s.duration_ms,
        CASE WHEN t.finished_at IS NOT NULL
             THEN MAX(0, t.finished_at - t.created_at)
             ELSE NULL END
    ) AS duration_ms,
    t.error,
    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id) AS message_count,
    (SELECT COUNT(*) FROM messages m
        WHERE m.session_id = s.id AND m.payload ->> '$.role' = 'assistant') AS assistant_rounds,
    (SELECT COALESCE(SUM(
        CASE WHEN json_type(m.payload, '$.tool_calls') = 'array'
             THEN json_array_length(m.payload, '$.tool_calls')
             ELSE 0 END
     ), 0) FROM messages m WHERE m.session_id = s.id) AS tool_call_count,
    (SELECT COUNT(*) FROM sessions ch WHERE ch.parent_session_id = s.id) AS child_run_count,
    (SELECT COALESCE(SUM(CAST(json_extract(u.value, '$.usage.input_tokens') AS INTEGER)), 0)
        FROM json_each(c.usages) u) AS input_tokens,
    (SELECT COALESCE(SUM(CAST(json_extract(u.value, '$.usage.output_tokens') AS INTEGER)), 0)
        FROM json_each(c.usages) u) AS output_tokens,
    (SELECT COALESCE(SUM(COALESCE(
        CAST(json_extract(u.value, '$.usage.total_tokens') AS INTEGER),
        CAST(json_extract(u.value, '$.usage.input_tokens') AS INTEGER)
            + CAST(json_extract(u.value, '$.usage.output_tokens') AS INTEGER)
    )), 0) FROM json_each(c.usages) u) AS total_tokens,
    (SELECT COUNT(*) FROM json_each(c.usages)) AS llm_calls
FROM sessions s
JOIN turns t ON t.id = s.id
JOIN model_calls c ON c.id = s.id
";

pub(crate) fn load_turn_runs(
    conn: &mut SqliteConnection,
    turn_ids: &[&str],
) -> Result<BTreeMap<String, Vec<AgentRunSummary>>, ChatError> {
    let mut grouped: BTreeMap<String, Vec<AgentRunSummary>> = BTreeMap::new();
    for &turn_id in turn_ids {
        let rows = diesel::sql_query(format!(
            "{SUMMARY_SELECT} WHERE s.root_turn_id = ? ORDER BY json_array_length(s.call_path_key) ASC, t.created_at ASC, s.id ASC"
        ))
        .bind::<SqlText, _>(turn_id)
        .load::<SummaryRow>(conn)
        .context(DatabaseSnafu {
            operation: "load turn subagent runs",
        })?;
        if !rows.is_empty() {
            grouped.insert(
                turn_id.to_owned(),
                rows.into_iter().map(AgentRunSummary::from).collect(),
            );
        }
    }
    Ok(grouped)
}

#[derive(Queryable)]
struct RunMessageHeader {
    id: String,
    run_id: String,
    sequence: i64,
    role: String,
    bytes: i64,
    tool_id: Option<String>,
    calls: String,
}

#[derive(Deserialize)]
struct ToolHeader {
    id: String,
    name: String,
}

impl ChatDatabase {
    pub fn record_subagent_event(
        &self,
        invocation: &Invocation,
        envelope: &SubAgentEventEnvelope,
    ) -> Result<(), ChatError> {
        let mut recorder = SubAgentRecorder::new(self.path(), invocation.clone());
        recorder.record(envelope)
    }

    pub fn agent_run_tree(&self, turn_id: &str) -> Result<Vec<AgentRunSummary>, ChatError> {
        let mut conn = storage::connect(self.path())?;
        Ok(load_turn_runs(&mut conn, &[turn_id])?
            .remove(turn_id)
            .unwrap_or_default())
    }

    pub fn agent_run_summary(&self, run_id: &str) -> Result<Option<AgentRunSummary>, ChatError> {
        let mut conn = storage::connect(self.path())?;
        let row = diesel::sql_query(format!(
            "{SUMMARY_SELECT} WHERE s.id = ? AND s.parent_session_id IS NOT NULL"
        ))
        .bind::<SqlText, _>(run_id)
        .get_result::<SummaryRow>(&mut conn)
        .optional()
        .context(DatabaseSnafu {
            operation: "load subagent summary",
        })?;
        Ok(row.map(AgentRunSummary::from))
    }

    pub fn agent_run_page(
        &self,
        run_id: &str,
        range: Range<i64>,
    ) -> Result<AgentRunPage, ChatError> {
        let mut conn = storage::connect(self.path())?;
        let reader = Reader::open(self.path())?;
        conn.transaction(|conn| {
            let run: AgentRunSummary = diesel::sql_query(format!(
                "{SUMMARY_SELECT} WHERE s.id = ? AND s.parent_session_id IS NOT NULL"
            ))
            .bind::<SqlText, _>(run_id)
            .get_result::<SummaryRow>(conn)
            .optional()
            .context(DatabaseSnafu {
                operation: "load subagent run",
            })?
            .map(AgentRunSummary::from)
            .context(AgentRunMissingSnafu { id: run_id })?;

            let headers = messages::table
                .filter(messages::session_id.eq(run_id))
                .filter(messages::sequence.ge(range.start))
                .filter(messages::sequence.lt(range.end))
                .select((
                    messages::id,
                    messages::session_id,
                    messages::sequence,
                    sql::<SqlText>("payload ->> '$.role'"),
                    sql::<BigInt>("length(CAST(payload ->> '$.content' AS BLOB))"),
                    sql::<Nullable<SqlText>>("payload ->> '$.tool_call_id'"),
                    sql::<SqlText>("(SELECT json_group_array(json_object('id', value ->> '$.id', 'name', value ->> '$.name') ORDER BY key) FROM json_each(messages.payload, '$.tool_calls') WHERE type = 'object')"),
                ))
                .order(messages::sequence.asc())
                .load::<RunMessageHeader>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent message index",
                })?;

            let mut records = Vec::with_capacity(headers.len());
            for header in headers {
                let id: Arc<str> = header.id.into();
                let bytes = usize::try_from(header.bytes).context(IntegerSnafu {
                    operation: "size subagent message",
                })?;
                let content = if bytes == 0 {
                    Text::default()
                } else {
                    reader.message_text(&id, None)
                };
                let message = match header.role.as_str() {
                    "user" => DisplayMessage::User {
                        content,
                        placement: display::UserPlacement::Prompt,
                    },
                    "system" => DisplayMessage::System(content),
                    "assistant" => {
                        let calls: Vec<ToolHeader> =
                            serde_json::from_str(&header.calls).context(JsonSnafu)?;
                        let tools = calls
                            .into_iter()
                            .enumerate()
                            .map(|(index, call)| DisplayTool {
                                id: call.id,
                                name: call.name,
                                arguments: reader.message_text(&id, Some(index)),
                            })
                            .collect();
                        DisplayMessage::Assistant { content, tools }
                    }
                    "tool" => DisplayMessage::ToolResult {
                        id: header.tool_id.context(InvalidSnafu {
                            field: "subagent message",
                            reason: "tool result missing tool_call_id",
                        })?,
                        content,
                        bytes,
                    },
                    _ => {
                        return InvalidSnafu {
                            field: "subagent message",
                            reason: "unknown message role",
                        }
                        .fail();
                    }
                };
                records.push(AgentRunRecord {
                    id,
                    run_id: header.run_id,
                    sequence: header.sequence,
                    message,
                });
            }

            let children = diesel::sql_query(format!(
                "{SUMMARY_SELECT} WHERE s.parent_session_id = ? ORDER BY t.created_at ASC, s.id ASC"
            ))
            .bind::<SqlText, _>(run_id)
            .load::<SummaryRow>(conn)
            .context(DatabaseSnafu {
                operation: "load child subagent runs",
            })?
            .into_iter()
            .map(AgentRunSummary::from)
            .collect();

            let unfinished = display::drafts::unfinished(conn, &reader, run_id)?
                .into_iter()
                .map(|seg| AgentRunDraft {
                    model_call_id: seg.model_call_id.clone(),
                    text: seg.text.clone(),
                    tool: seg.tool.clone(),
                    output: seg.output.clone(),
                })
                .collect();

            let raw_usages = model_calls::table
                .find(run_id)
                .select(model_calls::usages)
                .first::<Option<String>>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent usages",
                })?;
            let usages: Vec<CallUsage> = match raw_usages.as_deref() {
                Some(json) => serde_json::from_str(json).context(JsonSnafu)?,
                None => Vec::new(),
            };

            Ok(AgentRunPage {
                run,
                range,
                messages: records,
                children,
                unfinished,
                usages,
            })
        })
    }
}
