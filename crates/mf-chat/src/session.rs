use crate::{
    ChatDatabase, ChatError, Message, Session,
    error::*,
    schema::{context_revisions, messages, model_calls, sessions, turns},
    storage,
};
use diesel::prelude::*;
use mf_runtime::NodeValue;
use snafu::{OptionExt, ResultExt, ensure};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_PAGE_SIZE: usize = 1000;

pub fn default_page_size() -> usize {
    50
}

#[derive(Clone, Debug, NodeValue)]
pub struct CreateSessionInputs {
    pub database_path: String,
    pub session_id: String,
    pub profile: String,
    pub system: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct SessionInputs {
    pub database_path: String,
    pub session_id: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct SessionOutputs {
    pub session: Session,
}

#[derive(Clone, Debug, NodeValue)]
pub struct RenameSessionInputs {
    pub database_path: String,
    pub session_id: String,
    pub title: String,
}

#[derive(Clone, Debug, NodeValue)]
pub struct ListSessionsInputs {
    pub database_path: String,
    #[value(default)]
    pub archived: bool,
    #[value(default = "default_page_size")]
    pub limit: usize,
    pub after_id: Option<String>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct SessionPage {
    pub sessions: Vec<Session>,
    pub next_after: Option<String>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct SessionPageOutputs {
    pub page: SessionPage,
}

#[derive(Clone, Debug, NodeValue)]
pub struct MessagesInputs {
    pub database_path: String,
    pub session_id: String,
    #[value(default = "default_page_size")]
    pub limit: usize,
    pub after_sequence: Option<i64>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct MessageRecord {
    pub message: Message,
    pub turn_state: String,
    #[value(default)]
    pub usages: Option<Vec<crate::CallUsage>>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct MessagePage {
    pub messages: Vec<MessageRecord>,
    pub next_after: Option<i64>,
}

#[derive(Clone, Debug, NodeValue)]
pub struct MessagePageOutputs {
    pub page: MessagePage,
}

pub fn now() -> Result<i64, ChatError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context(ClockSnafu)?;
    i64::try_from(elapsed.as_millis()).context(TimestampSnafu)
}

pub fn validate_page(limit: usize) -> Result<(), ChatError> {
    ensure!(
        (1..=MAX_PAGE_SIZE).contains(&limit),
        InvalidSnafu {
            field: "limit",
            reason: "must be between 1 and 1000"
        }
    );
    Ok(())
}

pub fn load(connection: &mut SqliteConnection, id: &str) -> Result<Session, ChatError> {
    sessions::table
        .find(id)
        .select(Session::as_select())
        .first(connection)
        .optional()
        .context(DatabaseSnafu {
            operation: "load chat session",
        })?
        .context(SessionMissingSnafu { id })
}

fn create(input: CreateSessionInputs, provisional: bool) -> Result<SessionOutputs, ChatError> {
    ensure!(
        !input.session_id.is_empty(),
        InvalidSnafu {
            field: "session_id",
            reason: "must be nonempty"
        }
    );
    ensure!(
        !input.profile.trim().is_empty(),
        InvalidSnafu {
            field: "profile",
            reason: "must be nonblank"
        }
    );
    let source = if input.title.is_some() && !provisional {
        "manual"
    } else {
        "provisional"
    };
    let title = input.title.unwrap_or_else(|| "New conversation".into());
    ensure!(
        !title.trim().is_empty(),
        InvalidSnafu {
            field: "title",
            reason: "must be nonblank"
        }
    );
    let timestamp = now()?;
    let session = Session {
        id: input.session_id,
        title,
        title_source: source.into(),
        title_revision: 0,
        profile: input.profile,
        system: input.system,
        archived: false,
        next_sequence: 0,
        created_at: timestamp,
        updated_at: timestamp,
        context_revision: 0,
    };
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        diesel::insert_into(sessions::table)
            .values(&session)
            .execute(connection)?;
        crate::context::seed(connection, &session)?;
        Ok(SessionOutputs { session })
    })
}

fn get(input: SessionInputs) -> Result<SessionOutputs, ChatError> {
    Ok(SessionOutputs {
        session: load(
            &mut storage::connect(Path::new(&input.database_path))?,
            &input.session_id,
        )?,
    })
}

fn rename(input: RenameSessionInputs) -> Result<SessionOutputs, ChatError> {
    ensure!(
        !input.title.trim().is_empty(),
        InvalidSnafu {
            field: "title",
            reason: "must be nonblank"
        }
    );
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        let session = load(connection, &input.session_id)?;
        let revision = session
            .title_revision
            .checked_add(1)
            .context(ArithmeticSnafu {
                operation: "advance title revision",
            })?;
        diesel::update(sessions::table.find(&input.session_id))
            .set((
                sessions::title.eq(&input.title),
                sessions::title_source.eq("manual"),
                sessions::title_revision.eq(revision),
                sessions::updated_at.eq(now()?),
            ))
            .execute(connection)?;
        Ok(SessionOutputs {
            session: load(connection, &input.session_id)?,
        })
    })
}

fn delete(input: SessionInputs) -> Result<SessionOutputs, ChatError> {
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        let session = load(connection, &input.session_id)?;
        let parent: Option<String> = sessions::table
            .find(&input.session_id)
            .select(sessions::parent_session_id)
            .first(connection)
            .context(DatabaseSnafu {
                operation: "check chat session parent",
            })?;
        ensure!(
            parent.is_none(),
            InvalidSnafu {
                field: "session_id",
                reason: "cannot delete a sub-agent session directly",
            }
        );

        let all_session_ids = sessions::table
            .filter(
                sessions::id
                    .eq(&input.session_id)
                    .or(sessions::root_session_id.eq(&input.session_id)),
            )
            .select(sessions::id);
        let has_running = diesel::select(diesel::dsl::exists(
            turns::table
                .filter(turns::session_id.eq_any(all_session_ids))
                .filter(turns::state.eq("running")),
        ))
        .get_result::<bool>(connection)
        .context(DatabaseSnafu {
            operation: "check active turns before deleting session",
        })?;
        ensure!(
            !has_running,
            SessionBusySnafu {
                id: &input.session_id
            }
        );

        diesel::delete(messages::table.filter(messages::session_id.eq_any(all_session_ids)))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete session messages",
            })?;
        diesel::delete(model_calls::table.filter(model_calls::session_id.eq_any(all_session_ids)))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete session model calls",
            })?;
        diesel::delete(
            context_revisions::table.filter(context_revisions::session_id.eq_any(all_session_ids)),
        )
        .execute(connection)
        .context(DatabaseSnafu {
            operation: "delete session context revisions",
        })?;
        diesel::update(turns::table.filter(turns::session_id.eq_any(all_session_ids)))
            .set(turns::retry_of.eq(None::<String>))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "clear retry links before deleting session",
            })?;

        // Delete sub-agent turns and sessions before root turns so SQLite's
        // `sessions.root_turn_id ON DELETE CASCADE` never fires while sub-agent turns still exist.
        let subagent_session_ids = sessions::table
            .filter(sessions::root_session_id.eq(&input.session_id))
            .select(sessions::id);
        diesel::delete(turns::table.filter(turns::session_id.eq_any(subagent_session_ids)))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete sub-agent turns",
            })?;
        diesel::delete(sessions::table.filter(sessions::root_session_id.eq(&input.session_id)))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete sub-agent sessions",
            })?;
        diesel::delete(turns::table.filter(turns::session_id.eq(&input.session_id)))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete session turns",
            })?;
        diesel::delete(sessions::table.find(&input.session_id))
            .execute(connection)
            .context(DatabaseSnafu {
                operation: "delete chat session",
            })?;

        Ok(SessionOutputs { session })
    })
}

fn set_archived(input: SessionInputs, archived: bool) -> Result<SessionOutputs, ChatError> {
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.immediate_transaction(|connection| {
        load(connection, &input.session_id)?;
        diesel::update(sessions::table.find(&input.session_id))
            .set((
                sessions::archived.eq(archived),
                sessions::updated_at.eq(now()?),
            ))
            .execute(connection)?;
        Ok(SessionOutputs {
            session: load(connection, &input.session_id)?,
        })
    })
}

fn list(input: ListSessionsInputs) -> Result<SessionPageOutputs, ChatError> {
    validate_page(input.limit)?;
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    let mut query = sessions::table
        .select(Session::as_select())
        .filter(sessions::parent_session_id.is_null())
        .filter(sessions::archived.eq(input.archived))
        .into_boxed();
    if let Some(id) = &input.after_id {
        let cursor = load(&mut connection, id)?;
        query = query.filter(
            sessions::created_at
                .gt(cursor.created_at)
                .or(sessions::created_at
                    .eq(cursor.created_at)
                    .and(sessions::id.gt(cursor.id))),
        );
    }
    let mut rows: Vec<Session> = query
        .order((sessions::created_at.asc(), sessions::id.asc()))
        .limit((input.limit + 1) as i64)
        .load(&mut connection)
        .context(DatabaseSnafu {
            operation: "list chat sessions",
        })?;
    let next_after = if rows.len() > input.limit {
        rows.truncate(input.limit);
        rows.last().map(|row| row.id.clone())
    } else {
        None
    };
    Ok(SessionPageOutputs {
        page: SessionPage {
            sessions: rows,
            next_after,
        },
    })
}

pub fn page_usages(
    connection: &mut SqliteConnection,
    session_id: &str,
    turn_ids: Vec<&str>,
) -> Result<std::collections::BTreeMap<String, Vec<crate::CallUsage>>, ChatError> {
    let calls = model_calls::table
        .filter(model_calls::session_id.eq(session_id))
        .filter(model_calls::turn_id.eq_any(turn_ids))
        .filter(model_calls::purpose.eq("conversation"))
        .select((model_calls::turn_id, model_calls::usages))
        .load::<(Option<String>, storage::StoredJson<Vec<crate::CallUsage>>)>(connection)
        .context(DatabaseSnafu {
            operation: "load message call facts",
        })?;
    Ok(calls
        .into_iter()
        .filter_map(|(id, calls)| Some((id?, Option::from(calls)?)))
        .collect())
}

fn message_page(input: MessagesInputs) -> Result<MessagePageOutputs, ChatError> {
    validate_page(input.limit)?;
    let mut connection = storage::connect(Path::new(&input.database_path))?;
    connection.transaction(|connection| {
        load(connection, &input.session_id)?;
        let after = input.after_sequence.unwrap_or(-1);
        let mut rows: Vec<(Message, String)> = messages::table
            .inner_join(turns::table)
            .filter(messages::session_id.eq(&input.session_id))
            .filter(messages::sequence.gt(after))
            .order(messages::sequence.asc())
            .limit((input.limit + 1) as i64)
            .select((Message::as_select(), turns::state))
            .load(connection)
            .context(DatabaseSnafu {
                operation: "list chat messages",
            })?;
        let next_after = if rows.len() > input.limit {
            rows.truncate(input.limit);
            rows.last().map(|row| row.0.sequence)
        } else {
            None
        };
        let mut usages = page_usages(
            connection,
            &input.session_id,
            rows.iter()
                .map(|(message, _)| message.turn_id.as_str())
                .collect(),
        )?;
        Ok(MessagePageOutputs {
            page: MessagePage {
                messages: rows
                    .into_iter()
                    .map(|(message, turn_state)| MessageRecord {
                        usages: usages.remove(&message.turn_id),
                        message,
                        turn_state,
                    })
                    .collect(),
                next_after,
            },
        })
    })
}

impl ChatDatabase {
    pub fn create_session(
        &self,
        profile: &str,
        system: Option<String>,
        title: Option<String>,
    ) -> Result<Session, ChatError> {
        self.create_session_record(profile, system, title, false)
    }

    /// Create a provisional session from the first prompt line, clipped in characters, not bytes.
    pub fn create_session_from_prompt(
        &self,
        profile: &str,
        prompt: &str,
        title_chars: usize,
    ) -> Result<Session, ChatError> {
        let title = prompt
            .trim()
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(title_chars)
            .collect();
        self.create_provisional_session(profile, None, title)
    }

    /// Creates a replaceable display title rather than a user-assigned name.
    pub fn create_provisional_session(
        &self,
        profile: &str,
        system: Option<String>,
        title: String,
    ) -> Result<Session, ChatError> {
        self.create_session_record(profile, system, Some(title), true)
    }

    fn create_session_record(
        &self,
        profile: &str,
        system: Option<String>,
        title: Option<String>,
        provisional: bool,
    ) -> Result<Session, ChatError> {
        let result: SessionOutputs = create(
            CreateSessionInputs {
                database_path: self
                    .path()
                    .to_str()
                    .context(PathSnafu { path: self.path() })?
                    .into(),
                session_id: uuid::Uuid::new_v4().to_string(),
                profile: profile.into(),
                system,
                title,
            },
            provisional,
        )?;
        Ok(result.session)
    }

    pub fn session(&self, id: &str) -> Result<Session, ChatError> {
        let result: SessionOutputs = get(SessionInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            session_id: id.into(),
        })?;
        Ok(result.session)
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<Session, ChatError> {
        let result: SessionOutputs = rename(RenameSessionInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            session_id: id.into(),
            title: title.into(),
        })?;
        Ok(result.session)
    }

    pub fn archive_session(&self, id: &str) -> Result<Session, ChatError> {
        self.change_archive(id, true)
    }
    pub fn restore_session(&self, id: &str) -> Result<Session, ChatError> {
        self.change_archive(id, false)
    }

    pub fn delete_session(&self, id: &str) -> Result<Session, ChatError> {
        let result = delete(SessionInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            session_id: id.into(),
        })?;
        Ok(result.session)
    }

    fn change_archive(&self, id: &str, archived: bool) -> Result<Session, ChatError> {
        let result = set_archived(
            SessionInputs {
                database_path: self
                    .path()
                    .to_str()
                    .context(PathSnafu { path: self.path() })?
                    .into(),
                session_id: id.into(),
            },
            archived,
        )?;
        Ok(result.session)
    }

    pub fn list_sessions(
        &self,
        archived: bool,
        limit: usize,
        after_id: Option<String>,
    ) -> Result<SessionPage, ChatError> {
        let result: SessionPageOutputs = list(ListSessionsInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            archived,
            limit,
            after_id,
        })?;
        Ok(result.page)
    }

    pub fn messages(
        &self,
        id: &str,
        limit: usize,
        after_sequence: Option<i64>,
    ) -> Result<MessagePage, ChatError> {
        let result: MessagePageOutputs = message_page(MessagesInputs {
            database_path: self
                .path()
                .to_str()
                .context(PathSnafu { path: self.path() })?
                .into(),
            session_id: id.into(),
            limit,
            after_sequence,
        })?;
        Ok(result.page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;

    #[test]
    fn session_query_errors_keep_typed_sources() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        storage::connect(database.path())
            .unwrap()
            .batch_execute("DROP TABLE sessions;")
            .unwrap();
        let error = database.list_sessions(false, 10, None).unwrap_err();
        assert!(matches!(&error, ChatError::Database { .. }));
        let mut source: Option<&dyn std::error::Error> = Some(&error);
        let mut found = false;
        while let Some(current) = source {
            found |= current.is::<diesel::result::Error>();
            source = current.source();
        }
        assert!(found);
    }

    #[test]
    fn session_apis_preserve_identity_pages_and_archived_data() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let first = database
            .create_session("profile-a", Some("system".into()), None)
            .unwrap();
        let second = database
            .create_session("profile-b", None, Some("Manual".into()))
            .unwrap();
        let page = database.list_sessions(false, 1, None).unwrap();
        let tail = database.list_sessions(false, 1, page.next_after).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(tail.sessions.len(), 1);
        assert_ne!(page.sessions[0].id, tail.sessions[0].id);
        assert!(tail.next_after.is_none());
        let renamed = database.rename_session(&first.id, "Renamed").unwrap();
        assert_eq!(renamed.title_source, "manual");
        assert_eq!(renamed.title_revision, 1);
        assert!(database.archive_session(&first.id).unwrap().archived);
        assert_eq!(
            database.list_sessions(false, 10, None).unwrap().sessions[0].id,
            second.id
        );
        assert_eq!(
            database.list_sessions(true, 10, None).unwrap().sessions[0].id,
            first.id
        );
        assert!(!database.restore_session(&first.id).unwrap().archived);
        assert!(database.session("missing").is_err());
        assert!(database.list_sessions(false, 0, None).is_err());
    }

    #[test]
    fn history_excludes_unsuccessful_turns_and_has_no_byte_limit() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let session = database
            .create_session("default", Some("instructions".into()), None)
            .unwrap();
        let other = database.create_session("default", None, None).unwrap();
        let identity = crate::ModelIdentity {
            profile: "default".into(),
            model: None,
        };
        let good = database
            .begin_turn(&session.id, "question", identity.clone(), None)
            .unwrap();
        database
            .complete_turn(
                good.invocation,
                crate::ConversationResult::assistant("x".repeat(1048576)),
            )
            .unwrap();
        let bad = database
            .begin_turn(&session.id, "failed question", identity, None)
            .unwrap();
        database
            .fail_turn(bad.invocation, "failed", "failed")
            .unwrap();
        let context = database.model_context(&session.id).unwrap();
        assert_eq!(context.messages.len(), 3);
        assert_eq!(context.revision, 1);
        assert!(
            matches!(&context.messages[0], mfn_llm::ChatMessage::System { content, .. } if content == "instructions")
        );
        assert!(
            matches!(&context.messages[1], mfn_llm::ChatMessage::User { content, .. } if content == "question")
        );
        assert!(
            matches!(&context.messages[2], mfn_llm::ChatMessage::Assistant { content, .. } if content.len() == 1048576)
        );
        assert!(
            database
                .model_context(&other.id)
                .unwrap()
                .messages
                .is_empty()
        );
        let page = database.messages(&session.id, 2, None).unwrap();
        let tail = database.messages(&session.id, 2, page.next_after).unwrap();
        assert_eq!(tail.messages[0].turn_state, "failed");
        assert_eq!(tail.messages[0].message.content(), "failed question");
    }

    #[test]
    fn prompt_titles_are_provisional_and_count_characters_on_the_first_line_only() {
        let directory = tempfile::tempdir().unwrap();
        let db = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        for (prompt, limit, expected) in [
            (" \n First line\r\nSecond line", 48, "First line"),
            ("🦀🦀🦀", 2, "🦀🦀"),
        ] {
            let session = db
                .create_session_from_prompt("work", prompt, limit)
                .unwrap();
            assert_eq!(session.title, expected);
            assert_eq!(session.title_source, "provisional");
            assert_eq!(session.profile, "work");
        }
        assert!(db.create_session_from_prompt("work", " \n", 72).is_err());
    }

    #[test]
    fn invalid_session_values_do_not_create_or_rename_records() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let base = CreateSessionInputs {
            database_path: database.path().to_str().unwrap().into(),
            session_id: "session".into(),
            profile: "default".into(),
            system: None,
            title: None,
        };
        let mut id = base.clone();
        id.session_id.clear();
        let mut profile = base.clone();
        profile.profile = " ".into();
        let mut title = base.clone();
        title.title = Some(" ".into());
        for (input, expected) in [(id, "session_id"), (profile, "profile"), (title, "title")] {
            assert!(
                matches!(create(input, false), Err(ChatError::Invalid { field, .. }) if field == expected)
            );
        }
        assert!(
            database
                .list_sessions(false, 10, None)
                .unwrap()
                .sessions
                .is_empty()
        );
        let owner = create(base, false).unwrap().session;
        assert!(matches!(
            rename(RenameSessionInputs {
                database_path: database.path().to_str().unwrap().into(),
                session_id: owner.id.clone(),
                title: " ".into(),
            }),
            Err(ChatError::Invalid { field: "title", .. })
        ));
        assert_eq!(database.session(&owner.id).unwrap().title, owner.title);
        let default = crate::nodes::ModelContextInputs::from_values(mf_runtime::Inputs::from([
            (
                "database_path".into(),
                database.path().to_str().unwrap().into(),
            ),
            ("session_id".into(), owner.id.clone().into()),
        ]))
        .unwrap();
        assert!(
            database
                .model_context(&default.session_id)
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn delete_session_removes_turns_retries_previews_and_subagents_and_rejects_busy() {
        let directory = tempfile::tempdir().unwrap();
        let database = ChatDatabase::open(directory.path().join("chat.sqlite")).unwrap();
        let target = database
            .create_session("default", Some("sys".into()), Some("To delete".into()))
            .unwrap();
        let sibling = database
            .create_session("default", None, Some("Keep me".into()))
            .unwrap();
        let identity = crate::ModelIdentity {
            profile: "default".into(),
            model: None,
        };

        // Turn 1: failed turn with a preview segment and chunk.
        let failed = database
            .begin_turn(&target.id, "first", identity.clone(), None)
            .unwrap();
        {
            let mut conn = storage::connect(database.path()).unwrap();
            diesel::sql_query(
                "INSERT INTO preview_segments (turn_id, model_call_id, part, bytes) VALUES (?, 'mc-1', 'text', 5)",
            )
            .bind::<diesel::sql_types::Text, _>(&failed.invocation.turn_id)
            .execute(&mut conn)
            .unwrap();
            diesel::sql_query(
                "INSERT INTO preview_chunks (segment_id, end_byte, value) VALUES (last_insert_rowid(), 5, 'hello')",
            )
            .execute(&mut conn)
            .unwrap();
        }
        // Reject deleting while a turn is running.
        assert!(matches!(
            database.delete_session(&target.id),
            Err(ChatError::SessionBusy { .. })
        ));
        database
            .fail_turn(failed.invocation.clone(), "failed", "boom")
            .unwrap();

        // Turn 2: retry of Turn 1 with nested sub-agent sessions.
        let retried = database
            .begin_turn(
                &target.id,
                "first",
                identity.clone(),
                Some(failed.invocation.turn_id.clone()),
            )
            .unwrap();
        let mut conn = storage::connect(database.path()).unwrap();
        conn.batch_execute(&format!(
            "INSERT INTO sessions (id, title, title_source, title_revision, profile, system, archived, next_sequence, created_at, updated_at, context_revision, root_session_id, root_turn_id, parent_session_id, call_path_key) \
             VALUES ('sub-1', 'researcher', 'manual', 0, 'default', NULL, 0, 1, 1, 1, 0, '{root}', '{turn}', '{root}', 'p1'), \
                    ('sub-2', 'nested', 'manual', 0, 'default', NULL, 0, 0, 2, 2, 0, '{root}', '{turn}', 'sub-1', 'p1/p2'); \
             INSERT INTO turns (id, session_id, retry_of, sequence, state, created_at, finished_at, error, context_revision, result_alternatives) \
             VALUES ('sub-1', 'sub-1', NULL, 0, 'succeeded', 1, 2, NULL, 0, NULL), \
                    ('sub-2', 'sub-2', NULL, 0, 'succeeded', 2, 3, NULL, 0, NULL); \
             INSERT INTO messages (id, session_id, turn_id, sequence, payload, created_at) \
             VALUES ('sub-msg-1', 'sub-1', 'sub-1', 0, '{{\"role\":\"assistant\",\"content\":\"found\"}}', 1); \
             INSERT INTO model_calls (id, session_id, turn_id, purpose, profile, model, state, started_at, usages) \
             VALUES ('sub-1', 'sub-1', 'sub-1', 'conversation', 'default', NULL, 'succeeded', 1, '[]'), \
                    ('sub-2', 'sub-2', 'sub-2', 'conversation', 'default', NULL, 'succeeded', 2, '[]');",
            root = target.id,
            turn = retried.invocation.turn_id,
        ))
        .unwrap();
        drop(conn);
        database
            .complete_turn(
                retried.invocation,
                crate::ConversationResult::assistant("recovered"),
            )
            .unwrap();

        // Direct deletion of a sub-agent session is rejected.
        assert!(matches!(
            database.delete_session("sub-1"),
            Err(ChatError::Invalid {
                field: "session_id",
                ..
            })
        ));

        // Sibling gets a committed turn that must survive deletion of `target`.
        let sib_turn = database
            .begin_turn(&sibling.id, "hi", identity, None)
            .unwrap();
        database
            .complete_turn(
                sib_turn.invocation,
                crate::ConversationResult::assistant("there"),
            )
            .unwrap();

        let deleted = database.delete_session(&target.id).unwrap();
        assert_eq!(deleted.id, target.id);
        assert_eq!(deleted.title, "To delete");
        assert!(matches!(
            database.session(&target.id),
            Err(ChatError::SessionMissing { .. })
        ));
        assert!(matches!(
            database.session("sub-1"),
            Err(ChatError::SessionMissing { .. })
        ));
        assert!(matches!(
            database.delete_session(&target.id),
            Err(ChatError::SessionMissing { .. })
        ));

        // Sibling remains intact and listed.
        let remaining = database.list_sessions(false, 10, None).unwrap();
        assert_eq!(remaining.sessions.len(), 1);
        assert_eq!(remaining.sessions[0].id, sibling.id);
        assert_eq!(
            database
                .messages(&sibling.id, 10, None)
                .unwrap()
                .messages
                .len(),
            2
        );
    }
}
