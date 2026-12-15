//! Nested sub-agent event protocol, durable SQLite persistence, and lazy replay queries.
//!
//! Sub-agent runs and their internal transcripts are stored in dedicated tables (`agent_runs`,
//! `agent_run_messages`, `agent_run_usages`, `agent_run_drafts`) strictly separated from the
//! parent conversation's `messages` and `context_revisions`, ensuring zero parent context
//! pollution while supporting full live streaming, crash recovery, usage attribution, and
//! on-demand UI replay.

use crate::{
    CallUsage, ChatDatabase, ChatError, ChatMessage, Invocation, TextDelta, ToolCallDelta,
    ToolOutputContext, ToolOutputUpdate,
    display::{
        self, Message as DisplayMessage, Reader, Text, Tool as DisplayTool, ToolCallPreview,
    },
    error::*,
    schema::{agent_run_drafts, agent_run_messages, agent_runs, model_calls, turns},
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
    let run_id = ensure_run_chain(conn, inv, &envelope.call_path, now)?;

    match &envelope.event {
        SubAgentEvent::RunStarted { data } => {
            let started_at = data.started_at.unwrap_or(now);
            diesel::update(agent_runs::table.find(&run_id))
                .set((
                    agent_runs::agent_name.eq(&data.agent_name),
                    agent_runs::model.eq(data.model.as_deref()),
                    agent_runs::started_at.eq(started_at),
                    agent_runs::state.eq("running"),
                    agent_runs::finished_at.eq(None::<i64>),
                    agent_runs::duration_ms.eq(None::<i64>),
                    agent_runs::error.eq(None::<String>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "update subagent run start",
                })?;
        }
        SubAgentEvent::Text { delta } => {
            upsert_draft(
                conn,
                &run_id,
                &delta.model_call_id,
                "",
                None,
                None,
                &delta.text,
                false,
            )?;
        }
        SubAgentEvent::ToolCall { delta } => {
            let part = delta.index.to_string();
            upsert_draft(
                conn,
                &run_id,
                &delta.model_call_id,
                &part,
                delta.id.as_deref(),
                delta.name.as_deref(),
                &delta.arguments,
                false,
            )?;
        }
        SubAgentEvent::ToolOutput { delta } => {
            let part = format!("output:{}", delta.context.tool_call_id);
            upsert_draft(
                conn,
                &run_id,
                &delta.context.model_call_id,
                &part,
                Some(&delta.context.tool_call_id),
                Some(&delta.context.name),
                &delta.value,
                true,
            )?;
        }
        SubAgentEvent::Message { data } => {
            let next_seq = agent_run_messages::table
                .filter(agent_run_messages::run_id.eq(&run_id))
                .select(sql::<Nullable<BigInt>>("MAX(sequence)"))
                .first::<Option<i64>>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent message sequence",
                })?
                .map_or(0, |last| last + 1);
            let payload = serde_json::to_string(&data.message).context(JsonSnafu)?;
            diesel::insert_into(agent_run_messages::table)
                .values((
                    agent_run_messages::id.eq(Uuid::new_v4().to_string()),
                    agent_run_messages::run_id.eq(&run_id),
                    agent_run_messages::sequence.eq(next_seq),
                    agent_run_messages::payload.eq(payload),
                    agent_run_messages::created_at.eq(now),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "insert subagent message",
                })?;
            // A committed assistant or tool result supersedes live drafts for this run's round.
            diesel::delete(agent_run_drafts::table.filter(agent_run_drafts::run_id.eq(&run_id)))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "clear settled subagent drafts",
                })?;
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
                profile: Some(usage_profile.clone()),
            });
            let state = if usage.error.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            let input_tokens = usage
                .usage
                .as_ref()
                .and_then(|map| map.get("input_tokens").copied());
            let output_tokens = usage
                .usage
                .as_ref()
                .and_then(|map| map.get("output_tokens").copied());
            let total_tokens = usage
                .usage
                .as_ref()
                .and_then(|map| map.get("total_tokens").copied())
                .or_else(|| match (input_tokens, output_tokens) {
                    (Some(i), Some(o)) => i.checked_add(o),
                    _ => None,
                });
            let elapsed_us = usage.timing.as_ref().map(|t| t.elapsed_us);
            let first_token_us = usage.timing.as_ref().and_then(|t| t.first_token_us);
            let payload = serde_json::to_string(&usage).context(JsonSnafu)?;
            let row_id = format!("{run_id}:{}", usage.call_id);
            diesel::sql_query(
                "INSERT INTO agent_run_usages (
                    id, session_id, turn_id, run_id, call_id, purpose, profile, model, state,
                    started_at, input_tokens, output_tokens, total_tokens, elapsed_us,
                    first_token_us, error, payload
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(run_id, call_id) DO UPDATE SET
                    model = excluded.model,
                    state = excluded.state,
                    started_at = COALESCE(excluded.started_at, started_at),
                    input_tokens = COALESCE(excluded.input_tokens, input_tokens),
                    output_tokens = COALESCE(excluded.output_tokens, output_tokens),
                    total_tokens = COALESCE(excluded.total_tokens, total_tokens),
                    elapsed_us = COALESCE(excluded.elapsed_us, elapsed_us),
                    first_token_us = COALESCE(excluded.first_token_us, first_token_us),
                    error = excluded.error,
                    payload = excluded.payload",
            )
            .bind::<SqlText, _>(&row_id)
            .bind::<SqlText, _>(&inv.session_id)
            .bind::<SqlText, _>(&inv.turn_id)
            .bind::<SqlText, _>(&run_id)
            .bind::<SqlText, _>(&usage.call_id)
            .bind::<SqlText, _>(SUBAGENT_PURPOSE)
            .bind::<SqlText, _>(&usage_profile)
            .bind::<SqlText, _>(&usage.model)
            .bind::<SqlText, _>(state)
            .bind::<Nullable<BigInt>, _>(usage.started_at.or(Some(now)))
            .bind::<Nullable<BigInt>, _>(input_tokens)
            .bind::<Nullable<BigInt>, _>(output_tokens)
            .bind::<Nullable<BigInt>, _>(total_tokens)
            .bind::<Nullable<BigInt>, _>(elapsed_us)
            .bind::<Nullable<BigInt>, _>(first_token_us)
            .bind::<Nullable<SqlText>, _>(usage.error.as_deref())
            .bind::<SqlText, _>(&payload)
            .execute(conn)
            .context(DatabaseSnafu {
                operation: "upsert subagent usage",
            })?;
            // Fill run.model if not yet known.
            diesel::update(
                agent_runs::table
                    .filter(agent_runs::id.eq(&run_id))
                    .filter(agent_runs::model.is_null()),
            )
            .set(agent_runs::model.eq(Some(&usage.model)))
            .execute(conn)
            .context(DatabaseSnafu {
                operation: "update subagent model from usage",
            })?;
        }
        SubAgentEvent::RunFinished { data } => {
            let finished_at = data.finished_at.unwrap_or(now);
            let started_at = agent_runs::table
                .find(&run_id)
                .select(agent_runs::started_at)
                .first::<i64>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent start timestamp",
                })?;
            let duration_ms = data
                .duration_ms
                .or_else(|| Some((finished_at - started_at).max(0)));
            diesel::update(agent_runs::table.find(&run_id))
                .set((
                    agent_runs::state.eq(&data.status),
                    agent_runs::finished_at.eq(Some(finished_at)),
                    agent_runs::duration_ms.eq(duration_ms),
                    agent_runs::error.eq(data.error.as_deref()),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "finish subagent run",
                })?;
            if data.status == "succeeded" {
                diesel::delete(
                    agent_run_drafts::table.filter(agent_run_drafts::run_id.eq(&run_id)),
                )
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "clear completed subagent drafts",
                })?;
            }
        }
    }

    Ok(())
}

fn ensure_run_chain(
    conn: &mut SqliteConnection,
    inv: &Invocation,
    call_path: &[AgentCallFrame],
    now: i64,
) -> Result<String, ChatError> {
    let mut parent_run_id: Option<String> = None;
    for depth in 1..=call_path.len() {
        let prefix = &call_path[..depth];
        let frame = &prefix[depth - 1];
        let path_key = call_path_key(prefix)?;
        let existing = agent_runs::table
            .filter(agent_runs::turn_id.eq(&inv.turn_id))
            .filter(agent_runs::call_path_key.eq(&path_key))
            .select(agent_runs::id)
            .first::<String>(conn)
            .optional()
            .context(DatabaseSnafu {
                operation: "lookup subagent run",
            })?;
        let run_id = if let Some(id) = existing {
            id
        } else {
            let id = Uuid::new_v4().to_string();
            diesel::insert_into(agent_runs::table)
                .values((
                    agent_runs::id.eq(&id),
                    agent_runs::session_id.eq(&inv.session_id),
                    agent_runs::turn_id.eq(&inv.turn_id),
                    agent_runs::parent_run_id.eq(parent_run_id.as_deref()),
                    agent_runs::parent_model_call_id.eq(&frame.model_call_id),
                    agent_runs::parent_tool_call_id.eq(&frame.tool_call_id),
                    agent_runs::call_path_key.eq(&path_key),
                    agent_runs::agent_name.eq(&frame.name),
                    agent_runs::model.eq(None::<String>),
                    agent_runs::depth.eq(depth as i64),
                    agent_runs::state.eq("running"),
                    agent_runs::started_at.eq(now),
                    agent_runs::finished_at.eq(None::<i64>),
                    agent_runs::duration_ms.eq(None::<i64>),
                    agent_runs::error.eq(None::<String>),
                ))
                .execute(conn)
                .context(DatabaseSnafu {
                    operation: "create subagent run",
                })?;
            id
        };
        parent_run_id = Some(run_id);
    }
    Ok(parent_run_id.expect("validated non-empty call_path"))
}

#[allow(clippy::too_many_arguments)]
fn upsert_draft(
    conn: &mut SqliteConnection,
    run_id: &str,
    model_call_id: &str,
    part: &str,
    tool_id: Option<&str>,
    name: Option<&str>,
    body: &str,
    replace: bool,
) -> Result<(), ChatError> {
    diesel::sql_query(
        "INSERT INTO agent_run_drafts (run_id, model_call_id, part, tool_id, name, value)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(run_id, model_call_id, part) DO UPDATE SET
             value = CASE WHEN ? THEN excluded.value ELSE value || excluded.value END,
             tool_id = COALESCE(excluded.tool_id, tool_id),
             name = COALESCE(excluded.name, name)",
    )
    .bind::<SqlText, _>(run_id)
    .bind::<SqlText, _>(model_call_id)
    .bind::<SqlText, _>(part)
    .bind::<Nullable<SqlText>, _>(tool_id.filter(|s| !s.trim().is_empty()))
    .bind::<Nullable<SqlText>, _>(name.filter(|s| !s.trim().is_empty()))
    .bind::<SqlText, _>(body)
    .bind::<diesel::sql_types::Bool, _>(replace)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "update subagent draft",
    })?;
    Ok(())
}

/// Settles any still-running sub-agent runs when their parent turn settles.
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
        "UPDATE agent_runs
         SET state = ?,
             finished_at = COALESCE(finished_at, ?),
             duration_ms = COALESCE(duration_ms, MAX(0, COALESCE(finished_at, ?) - started_at)),
             error = COALESCE(error, ?)
         WHERE turn_id = ? AND state = 'running'",
    )
    .bind::<SqlText, _>(run_state)
    .bind::<BigInt, _>(timestamp)
    .bind::<BigInt, _>(timestamp)
    .bind::<Nullable<SqlText>, _>(error)
    .bind::<SqlText, _>(turn_id)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "settle running subagent runs",
    })?;
    if terminal_state == "succeeded" {
        diesel::sql_query(
            "DELETE FROM agent_run_drafts
             WHERE run_id IN (SELECT id FROM agent_runs WHERE turn_id = ? AND state = 'succeeded')",
        )
        .bind::<SqlText, _>(turn_id)
        .execute(conn)
        .context(DatabaseSnafu {
            operation: "clear settled subagent drafts",
        })?;
    }
    Ok(())
}

/// Marks any still-running sub-agent runs as interrupted during crash recovery.
pub(crate) fn recover_running_runs(
    conn: &mut SqliteConnection,
    timestamp: i64,
) -> Result<usize, ChatError> {
    diesel::sql_query(
        "UPDATE agent_runs
         SET state = 'interrupted',
             finished_at = ?,
             duration_ms = MAX(0, ? - started_at),
             error = COALESCE(error, 'previous owner exited')
         WHERE state = 'running'",
    )
    .bind::<BigInt, _>(timestamp)
    .bind::<BigInt, _>(timestamp)
    .execute(conn)
    .context(DatabaseSnafu {
        operation: "recover interrupted subagent runs",
    })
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
    r.id,
    r.turn_id,
    r.parent_run_id,
    r.parent_model_call_id,
    r.parent_tool_call_id,
    r.agent_name,
    r.model,
    r.depth,
    r.state,
    r.started_at,
    r.finished_at,
    r.duration_ms,
    r.error,
    (SELECT COUNT(*) FROM agent_run_messages m WHERE m.run_id = r.id) AS message_count,
    (SELECT COUNT(*) FROM agent_run_messages m
        WHERE m.run_id = r.id AND m.payload ->> '$.role' = 'assistant') AS assistant_rounds,
    (SELECT COALESCE(SUM(
        CASE WHEN json_type(m.payload, '$.tool_calls') = 'array'
             THEN json_array_length(m.payload, '$.tool_calls')
             ELSE 0 END
     ), 0) FROM agent_run_messages m WHERE m.run_id = r.id) AS tool_call_count,
    (SELECT COUNT(*) FROM agent_runs c WHERE c.parent_run_id = r.id) AS child_run_count,
    (SELECT COALESCE(SUM(u.input_tokens), 0) FROM agent_run_usages u WHERE u.run_id = r.id) AS input_tokens,
    (SELECT COALESCE(SUM(u.output_tokens), 0) FROM agent_run_usages u WHERE u.run_id = r.id) AS output_tokens,
    (SELECT COALESCE(SUM(u.total_tokens), 0) FROM agent_run_usages u WHERE u.run_id = r.id) AS total_tokens,
    (SELECT COUNT(*) FROM agent_run_usages u WHERE u.run_id = r.id) AS llm_calls
FROM agent_runs r
";

pub(crate) fn load_turn_runs(
    conn: &mut SqliteConnection,
    turn_ids: &[&str],
) -> Result<BTreeMap<String, Vec<AgentRunSummary>>, ChatError> {
    let mut grouped: BTreeMap<String, Vec<AgentRunSummary>> = BTreeMap::new();
    for &turn_id in turn_ids {
        let rows = diesel::sql_query(format!(
            "{SUMMARY_SELECT} WHERE r.turn_id = ? ORDER BY r.depth ASC, r.started_at ASC, r.id ASC"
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

#[derive(Queryable)]
struct DraftRow {
    model_call_id: String,
    part: String,
    tool_id: Option<String>,
    name: Option<String>,
    value: String,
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
        let row = diesel::sql_query(format!("{SUMMARY_SELECT} WHERE r.id = ?"))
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
            let run: AgentRunSummary =
                diesel::sql_query(format!("{SUMMARY_SELECT} WHERE r.id = ?"))
                    .bind::<SqlText, _>(run_id)
                    .get_result::<SummaryRow>(conn)
                    .optional()
                    .context(DatabaseSnafu {
                        operation: "load subagent run",
                    })?
                    .map(AgentRunSummary::from)
                    .context(AgentRunMissingSnafu { id: run_id })?;

            let headers = agent_run_messages::table
                .filter(agent_run_messages::run_id.eq(run_id))
                .filter(agent_run_messages::sequence.ge(range.start))
                .filter(agent_run_messages::sequence.lt(range.end))
                .select((
                    agent_run_messages::id,
                    agent_run_messages::run_id,
                    agent_run_messages::sequence,
                    sql::<SqlText>("payload ->> '$.role'"),
                    sql::<BigInt>("length(CAST(payload ->> '$.content' AS BLOB))"),
                    sql::<Nullable<SqlText>>("payload ->> '$.tool_call_id'"),
                    sql::<SqlText>("(SELECT json_group_array(json_object('id', value ->> '$.id', 'name', value ->> '$.name') ORDER BY key) FROM json_each(agent_run_messages.payload, '$.tool_calls') WHERE type = 'object')"),
                ))
                .order(agent_run_messages::sequence.asc())
                .load::<RunMessageHeader>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent message index",
                })?;

            let mut messages = Vec::with_capacity(headers.len());
            for header in headers {
                let id: Arc<str> = header.id.into();
                let bytes = usize::try_from(header.bytes).context(IntegerSnafu {
                    operation: "size subagent message",
                })?;
                let content = if bytes == 0 {
                    Text::default()
                } else {
                    reader.agent_run_message_text(&id, None)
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
                                arguments: reader.agent_run_message_text(&id, Some(index)),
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
                messages.push(AgentRunRecord {
                    id,
                    run_id: header.run_id,
                    sequence: header.sequence,
                    message,
                });
            }

            let children = diesel::sql_query(format!(
                "{SUMMARY_SELECT} WHERE r.parent_run_id = ? ORDER BY r.started_at ASC, r.id ASC"
            ))
            .bind::<SqlText, _>(run_id)
            .load::<SummaryRow>(conn)
            .context(DatabaseSnafu {
                operation: "load child subagent runs",
            })?
            .into_iter()
            .map(AgentRunSummary::from)
            .collect();

            let draft_rows = agent_run_drafts::table
                .filter(agent_run_drafts::run_id.eq(run_id))
                .order(agent_run_drafts::id.asc())
                .select((
                    agent_run_drafts::model_call_id,
                    agent_run_drafts::part,
                    agent_run_drafts::tool_id,
                    agent_run_drafts::name,
                    agent_run_drafts::value,
                ))
                .load::<DraftRow>(conn)
                .context(DatabaseSnafu {
                    operation: "read subagent drafts",
                })?;

            let mut unfinished = Vec::with_capacity(draft_rows.len());
            for row in draft_rows {
                let (tool, output) = if let Some(id) = row.part.strip_prefix("output:") {
                    (
                        None,
                        Some(ToolOutputContext {
                            model_call_id: row.model_call_id.clone(),
                            tool_call_id: id.to_owned(),
                            name: row.name.unwrap_or_default(),
                        }),
                    )
                } else if row.part.is_empty() {
                    (None, None)
                } else {
                    (
                        Some(ToolCallPreview {
                            index: serde_json::from_str(&row.part).context(JsonSnafu)?,
                            id: row.tool_id,
                            name: row.name,
                        }),
                        None,
                    )
                };
                unfinished.push(AgentRunDraft {
                    model_call_id: row.model_call_id,
                    text: Text::inline(row.value),
                    tool,
                    output,
                });
            }

            #[derive(QueryableByName)]
            struct PayloadRow {
                #[diesel(sql_type = SqlText)]
                payload: String,
            }
            let usage_payloads = diesel::sql_query(
                "SELECT payload FROM agent_run_usages WHERE run_id = ? ORDER BY started_at ASC, id ASC",
            )
            .bind::<SqlText, _>(run_id)
            .load::<PayloadRow>(conn)
            .context(DatabaseSnafu {
                operation: "read subagent usages",
            })?;
            let usages = usage_payloads
                .into_iter()
                .map(|row| serde_json::from_str::<CallUsage>(&row.payload).context(JsonSnafu))
                .collect::<Result<Vec<_>, _>>()?;

            Ok(AgentRunPage {
                run,
                range,
                messages,
                children,
                unfinished,
                usages,
            })
        })
    }
}
