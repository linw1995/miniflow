use crate::{
    ChatDatabase, ChatError, Completion, ConversationContext, ConversationInputs,
    ConversationResult, ModelCall, Turn,
    error::*,
    schema::{messages, model_calls, sessions, turns},
    session,
    steering::Deliveries,
    storage,
};
use diesel::prelude::*;
use mf_runtime::NodeValue;
use serde::{Deserialize, Serialize};
use snafu::{OptionExt, ResultExt, ensure};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct Invocation {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
}

impl Invocation {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id: uuid::Uuid::new_v4().to_string(),
            call_id: uuid::Uuid::new_v4().to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, NodeValue)]
pub struct ModelIdentity {
    pub profile: String,
    pub model: Option<String>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct BeginTurnInputs {
    pub database_path: String,
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub prompt: String,
    pub model: ModelIdentity,
    pub retry_of: Option<String>,
    pub result_alternatives: Option<crate::ResultAlternatives>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct TurnStarted {
    pub database_path: String,
    pub invocation: Invocation,
    pub request: ConversationInputs,
}

#[derive(Clone, Debug, NodeValue)]
pub struct CompleteTurnInputs {
    pub database_path: String,
    pub invocation: Invocation,
    pub response: ConversationResult,
}

#[derive(Clone, Debug, NodeValue)]
pub struct CompletionOutputs {
    pub completion: Completion,
}

#[derive(Clone, Debug, NodeValue)]
pub struct FailTurnInputs {
    pub usages: Option<Vec<crate::CallUsage>>,
    pub database_path: String,
    pub invocation: Invocation,
    pub state: String,
    pub error: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct FailCallInputs {
    pub usages: Option<Vec<crate::CallUsage>>,
    pub database_path: String,
    pub call_id: String,
    pub state: String,
    pub error: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct Changed {
    pub changed: bool,
}

#[derive(Clone, Debug, NodeValue)]
pub struct RecordInputs {
    pub database_path: String,
    pub id: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct TurnOutputs {
    pub turn: Turn,
}

#[derive(Clone, Debug, NodeValue)]
pub struct TurnRequestOutputs {
    pub turn: Turn,
    pub prompt: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct CallOutputs {
    pub call: ModelCall,
}

#[derive(Clone, Debug, NodeValue)]
pub struct RecoveryInputs {
    pub database_path: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct RecoveryCounts {
    pub turns: i64,
    pub calls: i64,
}

#[derive(Clone, Debug, NodeValue)]
pub struct RecoveryOutputs {
    pub recovered: RecoveryCounts,
}

pub fn load_turn(connection: &mut SqliteConnection, id: &str) -> Result<Turn, ChatError> {
    turns::table
        .find(id)
        .select(Turn::as_select())
        .first(connection)
        .optional()
        .context(DatabaseSnafu {
            operation: "load chat turn",
        })?
        .context(TurnMissingSnafu { id })
}

pub fn load_call(connection: &mut SqliteConnection, id: &str) -> Result<ModelCall, ChatError> {
    let record: diesel::QueryResult<Option<ModelCall>> = model_calls::table
        .find(id)
        .first::<ModelCall>(connection)
        .optional();
    record
        .context(DatabaseSnafu {
            operation: "load model call",
        })?
        .context(CallMissingSnafu { id })
}

pub fn begin(input: BeginTurnInputs, queued_prompt: bool) -> Result<TurnStarted, ChatError> {
    ensure!(
        !input.prompt.is_empty(),
        InvalidSnafu {
            field: "prompt",
            reason: "must be nonempty"
        }
    );
    ensure!(
        !input.turn_id.is_empty() && !input.call_id.is_empty(),
        InvalidSnafu {
            field: "invocation",
            reason: "identifiers must be nonempty"
        }
    );
    ensure!(
        input
            .model
            .model
            .as_ref()
            .is_none_or(|model| !model.trim().is_empty()),
        InvalidSnafu {
            field: "model",
            reason: "model must be nonblank when supplied"
        }
    );
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        let owner = session::load(connection, &input.session_id)?;
        ensure!(!owner.archived, SessionArchivedSnafu { id: &owner.id });
        ensure!(
            owner.profile == input.model.profile,
            InvalidSnafu {
                field: "profile",
                reason: "does not match the session profile"
            }
        );
        let active = turns::table
            .filter(turns::session_id.eq(&owner.id))
            .filter(turns::state.eq("running"))
            .select(turns::id)
            .first::<String>(connection)
            .optional()
            .context(DatabaseSnafu {
                operation: "check active conversation turn",
            })?;
        ensure!(active.is_none(), SessionBusySnafu { id: &owner.id });
        if let Some(original) = &input.retry_of {
            let previous = load_turn(connection, original)?;
            ensure!(
                previous.session_id == owner.id
                    && matches!(
                        previous.state.as_str(),
                        "failed" | "cancelled" | "interrupted"
                    ),
                InvalidSnafu {
                    field: "retry_of",
                    reason: "must identify an unsuccessful turn in this session"
                }
            );
        }
        let mut context = crate::context::at(connection, &owner.id, owner.context_revision)?;
        let timestamp = session::now()?;
        let next = owner
            .next_sequence
            .checked_add(1)
            .context(ArithmeticSnafu {
                operation: "reserve message order",
            })?;
        let turn = Turn {
            id: input.turn_id.clone(),
            session_id: owner.id.clone(),
            retry_of: input.retry_of.clone(),
            sequence: owner.next_sequence,
            state: "running".into(),
            created_at: timestamp,
            finished_at: None,
            error: None,
            context_revision: owner.context_revision,
            result_alternatives: input.result_alternatives,
        };
        let message = crate::Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: owner.id.clone(),
            turn_id: turn.id.clone(),
            sequence: turn.sequence,
            payload: mfn_llm::ChatMessage::User {
                content: input.prompt.clone(),
                metadata: None,
            },
            created_at: timestamp,
        };
        context.messages.push(message.payload.clone());
        let call = ModelCall {
            usages: None,
            // Admission provenance belongs to the invocation, not the model's user message.
            metadata: queued_prompt.then(|| [("queued_prompt".into(), true.into())].into()),
            id: input.call_id.clone(),
            session_id: owner.id.clone(),
            turn_id: Some(turn.id.clone()),
            purpose: "conversation".into(),
            profile: input.model.profile.clone(),
            model: None,
            state: "running".into(),
            title_revision: Some(owner.title_revision),
            result_title: None,
            started_at: Some(timestamp),
            finished_at: None,
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            finish_reason: None,
            error: None,
            result_text: None,
            disposition: None,
            terminal_result: None,
        };
        diesel::insert_into(turns::table)
            .values(turn.clone())
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "begin chat turn",
            })?;
        diesel::insert_into(messages::table)
            .values(message)
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "save user message",
            })?;
        diesel::insert_into(model_calls::table)
            .values(call.clone())
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "begin conversation call",
            })?;
        diesel::update(sessions::table.find(&owner.id))
            .set((
                sessions::next_sequence.eq(next),
                sessions::updated_at.eq(timestamp),
            ))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "reserve session message order",
            })?;
        Ok(TurnStarted {
            database_path: input.database_path.clone(),
            invocation: Invocation {
                session_id: owner.id,
                turn_id: turn.id,
                call_id: call.id,
            },
            request: ConversationInputs {
                context: Some(ConversationContext {
                    title: crate::contract::TitleContext {
                        source: owner.title_source.clone(),
                        revision: owner.title_revision,
                        attempted: crate::title::attempted(connection, &input.session_id)?,
                        enabled: true,
                    },
                    model_context: crate::ModelContextRevision {
                        revision: owner.context_revision,
                    },
                    compaction: crate::CompactionContext::default(),
                }),
                messages: context.messages,
            },
        })
    })
}

pub fn validate_usages(usages: &[crate::CallUsage]) -> Result<(), ChatError> {
    let mut identities = std::collections::BTreeSet::new();
    for usage in usages {
        if let Some(attribution) = &usage.attribution {
            ensure!(
                attribution
                    .purpose
                    .iter()
                    .chain(attribution.profile.iter())
                    .all(|value| !value.trim().is_empty()),
                InvalidSnafu {
                    field: "usage attribution",
                    reason: "labels must be nonblank when supplied"
                }
            );
        }
        ensure!(
            !usage.call_id.trim().is_empty()
                && usage.started_at.is_none_or(|timestamp| timestamp >= 0)
                && identities.insert(&usage.call_id)
                && !usage.model.trim().is_empty()
                && usage
                    .error
                    .as_ref()
                    .is_none_or(|error| !error.trim().is_empty()),
            InvalidSnafu {
                field: "usages",
                reason: "requires unique call identities, model names, and nonblank errors"
            }
        );
        if let Some(node) = &usage.node {
            ensure!(
                !node.id.is_empty()
                    && !node.kind.is_empty()
                    && node
                        .path
                        .iter()
                        .all(|scope| !scope.node.is_empty() && scope.index >= 0),
                InvalidSnafu {
                    field: "usages",
                    reason: "requires valid node identities and scope indices"
                }
            );
        }
        validate_usage(usage.usage.as_ref())?;
        ensure!(
            usage
                .timing
                .as_ref()
                .is_none_or(crate::CallTiming::is_valid),
            InvalidSnafu {
                field: "call timing",
                reason: "requires nonnegative durations with first token no later than completion"
            }
        );
    }
    Ok(())
}

fn validate_usage(usage: Option<&BTreeMap<String, i64>>) -> Result<(), ChatError> {
    if let Some(usage) = usage {
        ensure!(
            usage.iter().all(|(key, count)| matches!(
                key.as_str(),
                "input_tokens" | "output_tokens" | "total_tokens"
            ) && *count >= 0),
            InvalidSnafu {
                field: "usage",
                reason: "requires supported nonnegative counters"
            }
        );
    }
    Ok(())
}

pub fn admitted_messages(
    connection: &mut SqliteConnection,
    turn: &Turn,
) -> Result<Vec<mfn_llm::ChatMessage>, ChatError> {
    let mut context = crate::context::at(connection, &turn.session_id, turn.context_revision)?;
    let user = messages::table
        .filter(messages::turn_id.eq(&turn.id))
        .filter(messages::session_id.eq(&turn.session_id))
        .filter(messages::sequence.eq(turn.sequence))
        .select(crate::Message::as_select())
        .first::<crate::Message>(connection)
        .context(DatabaseSnafu {
            operation: "load admitted user message",
        })?;
    ensure!(
        matches!(user.payload, mfn_llm::ChatMessage::User { .. }),
        InvalidSnafu {
            field: "admitted user",
            reason: "must retain the original user message"
        }
    );
    context.messages.push(user.payload);
    Ok(context.messages)
}

pub fn validate_admitted(
    connection: &mut SqliteConnection,
    turn: &Turn,
    response: &ConversationResult,
) -> Result<(), ChatError> {
    if let Some(alternatives) = turn.result_alternatives {
        alternatives.validate(response)?;
    }
    response.validate_against(&admitted_messages(connection, turn)?)
}

pub fn validate_result(reply: &ConversationResult) -> Result<(), ChatError> {
    reply.validate()
}

pub fn result_matches(call: &ModelCall, reply: &ConversationResult) -> bool {
    call.terminal_result.as_ref() == Some(reply)
}

pub fn saved_result(call: &ModelCall) -> Result<ConversationResult, ChatError> {
    call.terminal_result
        .clone()
        .context(ConflictSnafu { id: &call.id })
}

pub fn save_response(
    connection: &mut SqliteConnection,
    call_id: &str,
    reply: &ConversationResult,
    timestamp: i64,
    disposition: &str,
) -> Result<(), ChatError> {
    diesel::update(model_calls::table.find(call_id))
        .set((
            model_calls::state.eq(&reply.status),
            model_calls::finished_at.eq(Some(timestamp)),
            model_calls::disposition.eq(Some(disposition)),
            model_calls::usages.eq(storage::StoredJson::from(Some(reply.usages.clone()))),
            model_calls::result_title.eq(&reply.title),
            model_calls::error.eq(reply.error.as_deref().map(failure_summary)),
            model_calls::terminal_result.eq(storage::StoredJson::from(Some(reply.clone()))),
        ))
        .execute(connection)
        .context(DatabaseSnafu {
            operation: "save terminal transcript and call facts",
        })?;
    Ok(())
}

pub fn complete(
    input: CompleteTurnInputs,
    deliveries: &Deliveries,
) -> Result<CompletionOutputs, ChatError> {
    validate_result(&input.response)?;
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    let result = connection.immediate_transaction(|connection| {
        let call = load_call(connection, &input.invocation.call_id)?;
        ensure!(
            call.session_id == input.invocation.session_id
                && call.turn_id.as_deref() == Some(&input.invocation.turn_id)
                && call.purpose == "conversation",
            ConflictSnafu { id: &call.id }
        );
        let turn = load_turn(connection, &input.invocation.turn_id)?;
        ensure!(
            turn.session_id == call.session_id,
            ConflictSnafu { id: &call.id }
        );
        if call.terminal_result.is_some() {
            ensure!(
                turn.state == call.state
                    && turn.state == input.response.status
                    && result_matches(&call, &input.response),
                ConflictSnafu { id: &call.id }
            );
            return Ok(CompletionOutputs {
                completion: Completion {
                    invocation: input.invocation.clone(),
                    result: saved_result(&call)?,
                },
            });
        }
        ensure!(
            call.state == "running" && turn.state == "running",
            ConflictSnafu { id: &call.id }
        );
        deliveries.validate(&call.id, input.response.display_messages())?;
        validate_admitted(connection, &turn, &input.response)?;
        let owner = session::load(connection, &call.session_id)?;
        if input.response.status == "succeeded" {
            ensure!(
                owner.context_revision == turn.context_revision,
                ContextConflictSnafu {
                    session_id: &owner.id,
                    expected: turn.context_revision,
                    actual: owner.context_revision
                }
            );
        }
        let timestamp = session::now()?;
        let count =
            i64::try_from(input.response.display_messages().len()).context(IntegerSnafu {
                operation: "count display additions",
            })?;
        let next = owner
            .next_sequence
            .checked_add(count)
            .context(ArithmeticSnafu {
                operation: "allocate display message order",
            })?;
        for (index, payload) in input.response.display_messages().iter().enumerate() {
            let offset = i64::try_from(index).context(IntegerSnafu {
                operation: "order display additions",
            })?;
            let message = crate::Message {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: owner.id.clone(),
                turn_id: turn.id.clone(),
                sequence: owner
                    .next_sequence
                    .checked_add(offset)
                    .context(ArithmeticSnafu {
                        operation: "order display message",
                    })?,
                payload: payload.clone(),
                created_at: timestamp,
            };
            diesel::insert_into(messages::table)
                .values(message)
                .execute(connection)
                .context(DatabaseSnafu {
                    operation: "append display message",
                })?;
        }
        crate::display::settle_drafts(connection, &turn.id, &input.response)?;
        crate::subagent::settle_turn_runs(
            connection,
            &turn.id,
            &input.response.status,
            timestamp,
            input.response.error.as_deref().map(failure_summary),
        )?;
        save_response(
            connection,
            &call.id,
            &input.response,
            timestamp,
            "committed",
        )?;
        diesel::update(turns::table.find(&turn.id))
            .set((
                turns::state.eq(&input.response.status),
                turns::finished_at.eq(Some(timestamp)),
                turns::error.eq(input.response.error.as_deref().map(failure_summary)),
            ))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "settle chat turn",
            })?;
        if input.response.status == "succeeded" {
            crate::context::publish(connection, &owner, &turn, &input.response)?;
            crate::title::apply(
                connection,
                &call,
                input.response.title.as_deref(),
                timestamp,
            )?;
        }
        diesel::update(sessions::table.find(&owner.id))
            .set((
                sessions::next_sequence.eq(next),
                sessions::updated_at.eq(timestamp),
            ))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "advance transcript allocation",
            })?;
        Ok(CompletionOutputs {
            completion: Completion {
                invocation: input.invocation.clone(),
                result: saved_result(&load_call(connection, &call.id)?)?,
            },
        })
    });
    result.inspect(|_| deliveries.forget(&input.invocation.call_id))
}

pub fn failure_summary(text: &str) -> &str {
    let mut end = text.len().min(4096);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn finalize_call(
    connection: &mut SqliteConnection,
    id: &str,
    state: &str,
    error: &str,
    usages: Option<&[crate::CallUsage]>,
) -> Result<Changed, ChatError> {
    if let Some(usages) = usages {
        validate_usages(usages)?;
    }
    ensure!(
        matches!(state, "failed" | "cancelled" | "interrupted"),
        InvalidSnafu {
            field: "state",
            reason: "requires a failure terminal state"
        }
    );
    let call = load_call(connection, id)?;
    if call.state != "running" {
        if call.state != "succeeded"
            && let Some(usages) = usages
        {
            ensure!(call.usages.as_deref() == Some(usages), ConflictSnafu { id });
        }
        return Ok(Changed { changed: false });
    }
    let timestamp = session::now()?;
    diesel::update(model_calls::table.find(id))
        .set((
            model_calls::state.eq(state),
            model_calls::usages.eq(storage::StoredJson::from(
                usages.map(<[_]>::to_vec).or(call.usages.clone()),
            )),
            model_calls::finished_at.eq(Some(timestamp)),
            model_calls::error.eq(Some(failure_summary(error))),
        ))
        .execute(connection)
        .context(DatabaseSnafu {
            operation: "finalize failed model call",
        })?;
    if call.purpose == "conversation" {
        let turn_id = call.turn_id.as_deref().context(ConflictSnafu { id })?;
        diesel::update(
            turns::table
                .find(turn_id)
                .filter(turns::state.eq("running")),
        )
        .set((
            turns::state.eq(state),
            turns::finished_at.eq(Some(timestamp)),
            turns::error.eq(Some(failure_summary(error))),
        ))
        .execute(connection)
        .context(DatabaseSnafu {
            operation: "finalize failed chat turn",
        })?;
        crate::subagent::settle_turn_runs(
            connection,
            turn_id,
            state,
            timestamp,
            Some(failure_summary(error)),
        )?;
    }
    Ok(Changed { changed: true })
}

pub fn fail(input: FailTurnInputs) -> Result<Changed, ChatError> {
    if let Some(usages) = &input.usages {
        validate_usages(usages)?;
    }
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        let call = load_call(connection, &input.invocation.call_id)?;
        ensure!(
            call.session_id == input.invocation.session_id
                && call.turn_id.as_deref() == Some(&input.invocation.turn_id)
                && call.purpose == "conversation",
            ConflictSnafu { id: &call.id }
        );
        finalize_call(
            connection,
            &call.id,
            &input.state,
            &input.error,
            input.usages.as_deref(),
        )
    })
}

fn fail_call(input: FailCallInputs) -> Result<Changed, ChatError> {
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        finalize_call(
            connection,
            &input.call_id,
            &input.state,
            &input.error,
            input.usages.as_deref(),
        )
    })
}

fn get_turn(input: RecordInputs) -> Result<TurnOutputs, ChatError> {
    Ok(TurnOutputs {
        turn: load_turn(
            &mut storage::connect(Path::new(&input.database_path))?,
            &input.id,
        )?,
    })
}

fn get_call(input: RecordInputs) -> Result<CallOutputs, ChatError> {
    Ok(CallOutputs {
        call: load_call(
            &mut storage::connect(Path::new(&input.database_path))?,
            &input.id,
        )?,
    })
}

pub fn get_request(input: RecordInputs) -> Result<TurnRequestOutputs, ChatError> {
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    let turn = load_turn(&mut connection, &input.id)?;
    let user = messages::table
        .filter(messages::turn_id.eq(&turn.id))
        .filter(messages::sequence.eq(turn.sequence))
        .select(crate::Message::as_select())
        .first::<crate::Message>(&mut connection)
        .context(DatabaseSnafu {
            operation: "load original turn prompt",
        })?;
    ensure!(
        user.role() == "user",
        InvalidSnafu {
            field: "turn request",
            reason: "requires the admitted user"
        }
    );
    let prompt = user.content().to_owned();
    Ok(TurnRequestOutputs { turn, prompt })
}

pub fn recover(input: RecoveryInputs) -> Result<RecoveryOutputs, ChatError> {
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        let timestamp = session::now()?;
        let calls = diesel::update(model_calls::table.filter(model_calls::state.eq("running")))
            .set((
                model_calls::state.eq("interrupted"),
                model_calls::finished_at.eq(Some(timestamp)),
                model_calls::error.eq(Some("previous owner exited")),
            ))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "recover interrupted model calls",
            })?;
        let turns = diesel::update(turns::table.filter(turns::state.eq("running")))
            .set((
                turns::state.eq("interrupted"),
                turns::finished_at.eq(Some(timestamp)),
                turns::error.eq(Some("previous owner exited")),
            ))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "recover interrupted chat turns",
            })?;
        crate::subagent::recover_running_runs(connection, timestamp)?;
        Ok(RecoveryOutputs {
            recovered: RecoveryCounts {
                turns: i64::try_from(turns).context(IntegerSnafu {
                    operation: "count recovered turns",
                })?,
                calls: i64::try_from(calls).context(IntegerSnafu {
                    operation: "count recovered calls",
                })?,
            },
        })
    })
}

impl ChatDatabase {
    pub fn begin_turn(
        &self,
        session_id: &str,
        prompt: &str,
        model: ModelIdentity,
        retry_of: Option<String>,
    ) -> Result<TurnStarted, ChatError> {
        self.begin_turn_with_invocation(Invocation::new(session_id), prompt, model, retry_of)
    }

    pub fn begin_turn_with_invocation(
        &self,
        invocation: Invocation,
        prompt: &str,
        model: ModelIdentity,
        retry_of: Option<String>,
    ) -> Result<TurnStarted, ChatError> {
        begin(
            BeginTurnInputs {
                database_path: self
                    .path()
                    .to_str()
                    .context(PathSnafu { path: self.path() })?
                    .into(),
                session_id: invocation.session_id,
                turn_id: invocation.turn_id,
                call_id: invocation.call_id,
                prompt: prompt.into(),
                model,
                retry_of,
                result_alternatives: None,
            },
            false,
        )
    }

    pub fn validate_completion(
        &self,
        invocation: &Invocation,
        response: &ConversationResult,
    ) -> Result<(), ChatError> {
        let mut connection = storage::connect(self.path())?;
        connection.transaction(|connection| {
            let call = load_call(connection, &invocation.call_id)?;
            let turn = load_turn(connection, &invocation.turn_id)?;
            ensure!(
                call.session_id == invocation.session_id
                    && turn.session_id == invocation.session_id
                    && call.turn_id.as_deref() == Some(invocation.turn_id.as_str())
                    && call.purpose == "conversation",
                ConflictSnafu {
                    id: &invocation.call_id
                }
            );
            if !result_matches(&call, response) {
                self.deliveries
                    .validate(&call.id, response.display_messages())?;
            }
            validate_admitted(connection, &turn, response)
        })
    }

    pub fn complete_turn(
        &self,
        invocation: Invocation,
        response: ConversationResult,
    ) -> Result<Completion, ChatError> {
        let input = CompleteTurnInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            invocation,
            response,
        };
        Ok(complete(input, &self.deliveries)?.completion)
    }

    pub fn fail_turn_with_usages(
        &self,
        invocation: Invocation,
        error: &str,
        usages: Vec<crate::CallUsage>,
    ) -> Result<bool, ChatError> {
        let call_id = invocation.call_id.clone();
        let result = fail(FailTurnInputs {
            usages: Some(usages),
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            invocation,
            state: "failed".into(),
            error: error.into(),
        })?;
        self.deliveries.forget(&call_id);
        Ok(result.changed)
    }

    pub fn fail_turn(
        &self,
        invocation: Invocation,
        state: &str,
        error: &str,
    ) -> Result<bool, ChatError> {
        let call_id = invocation.call_id.clone();
        let result = fail(FailTurnInputs {
            usages: None,
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            invocation,
            state: state.into(),
            error: error.into(),
        })?;
        self.deliveries.forget(&call_id);
        Ok(result.changed)
    }

    pub fn fail_call(&self, call_id: &str, state: &str, error: &str) -> Result<bool, ChatError> {
        self.fail_call_with_usages(call_id, state, error, None)
    }

    pub fn fail_call_with_usages(
        &self,
        call_id: &str,
        state: &str,
        error: &str,
        usages: Option<Vec<crate::CallUsage>>,
    ) -> Result<bool, ChatError> {
        let result = fail_call(FailCallInputs {
            usages,
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            call_id: call_id.into(),
            state: state.into(),
            error: error.into(),
        })?;
        self.deliveries.forget(call_id);
        Ok(result.changed)
    }

    pub fn turn(&self, id: &str) -> Result<Turn, ChatError> {
        let result: TurnOutputs = get_turn(RecordInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            id: id.into(),
        })?;
        Ok(result.turn)
    }

    pub fn call(&self, id: &str) -> Result<ModelCall, ChatError> {
        let result: CallOutputs = get_call(RecordInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            id: id.into(),
        })?;
        Ok(result.call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;

    fn identity() -> ModelIdentity {
        ModelIdentity {
            profile: "default".into(),
            model: Some("test-model".into()),
        }
    }
    fn reply(text: &str) -> ConversationResult {
        ConversationResult {
            usages: vec![crate::CallUsage {
                timing: None,
                attribution: None,
                started_at: None,
                call_id: "reported-call".into(),
                node: None,
                model: "test-model".into(),
                usage: Some(BTreeMap::from([
                    ("input_tokens".into(), 2),
                    ("output_tokens".into(), 1),
                ])),
                error: None,
            }],
            ..ConversationResult::assistant(text)
        }
    }

    #[test]
    fn completion_is_atomic_idempotent_and_rejects_conflicting_replay() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let session = database.create_session("default", None, None).unwrap();
        let begun = database
            .begin_turn(&session.id, "question", identity(), None)
            .unwrap();
        let mut connection = storage::connect(database.path()).unwrap();
        connection.batch_execute("CREATE TRIGGER reject_completion BEFORE UPDATE ON model_calls WHEN NEW.state = 'succeeded' BEGIN SELECT RAISE(ABORT, 'injected completion failure'); END;").unwrap();
        assert!(
            database
                .complete_turn(begun.invocation.clone(), reply("answer"))
                .is_err()
        );
        assert_eq!(
            database
                .messages(&session.id, 10, None)
                .unwrap()
                .messages
                .len(),
            1
        );
        assert_eq!(
            database.turn(&begun.invocation.turn_id).unwrap().state,
            "running"
        );
        assert_eq!(
            database
                .call(&begun.invocation.call_id)
                .unwrap()
                .output_tokens,
            None
        );
        connection
            .batch_execute("DROP TRIGGER reject_completion;")
            .unwrap();
        let first = database
            .complete_turn(begun.invocation.clone(), reply("answer"))
            .unwrap();
        let second = database
            .complete_turn(begun.invocation.clone(), reply("answer"))
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(
            database
                .messages(&session.id, 10, None)
                .unwrap()
                .messages
                .len(),
            2
        );
        let stored = database.call(&begun.invocation.call_id).unwrap();
        assert_eq!(stored.usages, Some(reply("answer").usages));
        assert_eq!(
            (
                stored.input_tokens,
                stored.output_tokens,
                stored.total_tokens
            ),
            (None, None, None)
        );
        assert!(
            database
                .complete_turn(begun.invocation.clone(), reply("different"))
                .is_err()
        );
        assert!(
            !database
                .fail_turn(begun.invocation, "cancelled", "late cancellation")
                .unwrap()
        );
    }

    #[test]
    fn failed_turns_remain_inspectable_and_model_retries_get_new_identities() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let session = database.create_session("default", None, None).unwrap();
        let first = database
            .begin_turn(&session.id, "first", identity(), None)
            .unwrap();
        database
            .fail_turn(first.invocation.clone(), "failed", "provider failure")
            .unwrap();
        let second = database
            .begin_turn(
                &session.id,
                "retry",
                identity(),
                Some(first.invocation.turn_id.clone()),
            )
            .unwrap();
        assert_ne!(first.invocation.call_id, second.invocation.call_id);
        assert_ne!(first.invocation.turn_id, second.invocation.turn_id);
        assert_eq!(second.request.messages.len(), 1);
        assert_eq!(second.request.prompt().unwrap(), "retry");
        database
            .complete_turn(second.invocation.clone(), reply("answer"))
            .unwrap();
        let history = database.model_context(&session.id).unwrap();
        assert_eq!(history.messages.len(), 2);
        assert!(
            matches!(&history.messages[0], mfn_llm::ChatMessage::User { content, .. } if content == "retry")
        );
        assert_eq!(
            database.turn(&second.invocation.turn_id).unwrap().retry_of,
            Some(first.invocation.turn_id)
        );
        assert_eq!(
            database
                .messages(&session.id, 10, None)
                .unwrap()
                .messages
                .len(),
            3
        );
        database.archive_session(&session.id).unwrap();
        assert!(
            database
                .begin_turn(&session.id, "archived", identity(), None)
                .is_err()
        );
    }

    #[test]
    fn concurrent_turn_admission_is_per_session_and_releases_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let session = database.create_session("default", None, None).unwrap();
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| database.begin_turn(&session.id, "a", identity(), None));
            let second = scope.spawn(|| database.begin_turn(&session.id, "b", identity(), None));
            [
                first.join().unwrap().is_ok(),
                second.join().unwrap().is_ok(),
            ]
        });
        assert_eq!(results.into_iter().filter(|success| *success).count(), 1);
        let other = database.create_session("default", None, None).unwrap();
        assert!(
            database
                .begin_turn(&other.id, "other", identity(), None)
                .is_ok()
        );
    }

    #[test]
    fn recovery_requires_ownership_and_never_retries_abandoned_calls() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("chat.sqlite");
        let database = ChatDatabase::open(&path).unwrap();
        let session = database.create_session("default", None, None).unwrap();
        let begun = database
            .begin_turn(&session.id, "pending", identity(), None)
            .unwrap();
        assert!(matches!(
            ChatDatabase::open(&path),
            Err(ChatError::Busy { .. })
        ));
        assert_eq!(
            database.turn(&begun.invocation.turn_id).unwrap().state,
            "running"
        );
        drop(database);
        let reopened = ChatDatabase::open(&path).unwrap();
        assert_eq!(
            reopened.turn(&begun.invocation.turn_id).unwrap().state,
            "interrupted"
        );
        let call = reopened.call(&begun.invocation.call_id).unwrap();
        assert_eq!(call.state, "interrupted");
        assert_eq!(call.total_tokens, None);
        assert!(
            reopened
                .model_context(&session.id)
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn invalid_begin_requests_do_not_reserve_message_order() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let owner = database.create_session("default", None, None).unwrap();
        let other = database.create_session("default", None, None).unwrap();
        let previous = database
            .begin_turn(&other.id, "other", identity(), None)
            .unwrap();
        database
            .fail_turn(previous.invocation.clone(), "failed", "failed")
            .unwrap();
        let base = BeginTurnInputs {
            database_path: database.path().to_str().unwrap().into(),
            session_id: owner.id.clone(),
            turn_id: "turn".into(),
            call_id: "call".into(),
            prompt: "question".into(),
            model: identity(),
            retry_of: None,
            result_alternatives: None,
        };
        let mut prompt = base.clone();
        prompt.prompt.clear();
        let mut invocation = base.clone();
        invocation.call_id.clear();
        let mut model = base.clone();
        model.model.model = Some(String::new());
        let mut profile = base.clone();
        profile.model.profile = "different".into();
        let mut retry = base.clone();
        retry.retry_of = Some(previous.invocation.turn_id);
        for (input, expected) in [
            (prompt, "prompt"),
            (invocation, "invocation"),
            (model, "model"),
            (profile, "profile"),
            (retry, "retry_of"),
        ] {
            assert!(
                matches!(begin(input, false), Err(ChatError::Invalid { field, .. }) if field == expected)
            );
        }
        assert_eq!(database.session(&owner.id).unwrap().next_sequence, 0);
        assert!(
            database
                .messages(&owner.id, 10, None)
                .unwrap()
                .messages
                .is_empty()
        );
        assert_eq!(begin(base, false).unwrap().invocation.call_id, "call");
    }

    #[test]
    fn invalid_completions_preserve_running_state_and_unicode_errors_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let owner = database.create_session("default", None, None).unwrap();
        let begun = database
            .begin_turn(&owner.id, "question", identity(), None)
            .unwrap();
        let base = CompleteTurnInputs {
            database_path: database.path().to_str().unwrap().into(),
            invocation: begun.invocation.clone(),
            response: reply("answer"),
        };
        let mut empty = base.clone();
        empty.response.update = crate::MessageUpdate::Append {
            messages: Vec::new(),
        };
        let mut negative = base.clone();
        negative.response.usages[0].usage = Some(BTreeMap::from([("input_tokens".into(), -1)]));
        let mut unsupported = base.clone();
        unsupported.response.usages[0].usage = Some(BTreeMap::from([("cost".into(), 1)]));
        for input in [empty, negative, unsupported] {
            assert!(matches!(
                complete(input, &database.deliveries),
                Err(ChatError::Invalid { .. })
            ));
        }
        let mut foreign = base.clone();
        foreign.invocation.session_id = "different".into();
        assert!(matches!(
            complete(foreign.clone(), &database.deliveries),
            Err(ChatError::Conflict { .. })
        ));
        assert!(matches!(
            fail(FailTurnInputs {
                usages: None,
                database_path: base.database_path.clone(),
                invocation: foreign.invocation,
                state: "failed".into(),
                error: "wrong identity".into(),
            }),
            Err(ChatError::Conflict { .. })
        ));
        assert!(matches!(
            fail_call(FailCallInputs {
                usages: None,
                database_path: base.database_path.clone(),
                call_id: begun.invocation.call_id.clone(),
                state: "running".into(),
                error: "invalid terminal state".into(),
            }),
            Err(ChatError::Invalid { field: "state", .. })
        ));
        assert_eq!(
            database.turn(&begun.invocation.turn_id).unwrap().state,
            "running"
        );
        assert_eq!(
            database
                .messages(&owner.id, 10, None)
                .unwrap()
                .messages
                .len(),
            1
        );
        let error = format!("{}{}", "x".repeat(4095), "\u{1f4ac}".repeat(3));
        database
            .fail_turn(begun.invocation.clone(), "failed", &error)
            .unwrap();
        let saved = database.turn(&begun.invocation.turn_id).unwrap();
        assert_eq!(saved.error.unwrap(), "x".repeat(4095));
        assert!(matches!(
            complete(base, &database.deliveries),
            Err(ChatError::Conflict { .. })
        ));
    }
}
