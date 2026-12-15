use super::*;
use crate::{ConversationResult, ModelIdentity, PreviewDelta, TextDelta, ToolCallDelta};
use serde_json::json;

#[test]
fn index_reads_only_the_requested_saved_field_and_does_not_own_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let db = ChatDatabase::open(&path).unwrap();
    let session = db.create_session("default", None, None).unwrap();
    let begun = db
        .begin_turn(
            &session.id,
            "ask",
            ModelIdentity {
                profile: "default".into(),
                model: None,
            },
            None,
        )
        .unwrap();
    let raw = "A\0é\n".repeat(48 * 1024);
    let args = json!({"text": raw, "nested": [null, 42, false]});
    let result = ConversationResult::append(serde_json::from_value(json!([
        {"role":"assistant", "content":"before", "tool_calls":[{"id":"first", "name":"search", "arguments":args}, {"id":"second", "name":"show", "arguments":{}}]},
        {"role":"tool", "tool_call_id":"second", "content":raw},
        {"role":"tool", "tool_call_id":"first", "content":""},
        {"role":"assistant", "content":"complete"}
    ])).unwrap());
    db.complete_turn(begun.invocation.clone(), result).unwrap();
    let page = db.display_page(&session.id, 2, Some(0)).unwrap();
    assert_eq!(page.messages.len(), 2);
    let Message::Assistant { content, tools } = &page.messages[0].message else {
        panic!("expected assistant");
    };
    let Message::ToolResult {
        id,
        content: output,
        bytes,
    } = &page.messages[1].message
    else {
        panic!("expected result");
    };
    assert_eq!(id, "second");
    assert_eq!(*bytes, raw.len());
    assert_eq!(tools[0].id, "first");
    assert_eq!(tools[1].name, "show");
    let reply = db.display_reply(&begun.invocation, 4).unwrap();
    assert!(db.display_reply(&begun.invocation, 3).is_err());
    assert_eq!(reply.last().unwrap().content().load().unwrap(), "complete");
    drop(db);
    let _reopened = ChatDatabase::open(&path).unwrap();
    assert_eq!(output.load().unwrap(), raw);
    // Mutate the fixture after indexing: an eager page or a body copied from the
    // settlement would still return the old text. Other fields must be independent.
    diesel::sql_query(
        "UPDATE messages SET payload = json_set(payload, '$.content', 'after') WHERE id = ?",
    )
    .bind::<sql_types::Text, _>(&*page.messages[0].id)
    .execute(&mut storage::connect(&path).unwrap())
    .unwrap();
    assert_eq!(content.load().unwrap(), "after");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&tools[0].arguments.load().unwrap()).unwrap(),
        args
    );
    assert_eq!(tools[1].arguments.load().unwrap(), "{}");
}

fn model() -> ModelIdentity {
    ModelIdentity {
        profile: "default".into(),
        model: None,
    }
}

fn text(call: &str, value: &str) -> PreviewDelta {
    TextDelta {
        model_call_id: call.into(),
        text: value.into(),
    }
    .into()
}

fn tool(call: &str, index: u64, id: Option<&str>, value: &str) -> PreviewDelta {
    ToolCallDelta {
        model_call_id: call.into(),
        index,
        id: id.map(str::to_owned),
        name: id.map(|_| "lookup".into()),
        arguments: value.into(),
    }
    .into()
}

fn output(model: &str, id: &str, value: &str) -> PreviewDelta {
    PreviewDelta::ToolOutput {
        delta: crate::ToolOutputUpdate {
            context: crate::ToolOutputContext {
                model_call_id: model.into(),
                tool_call_id: id.into(),
                name: "bash".into(),
            },
            value: value.into(),
        },
    }
}

#[test]
fn staged_receipts_use_the_same_stream_keys_as_live_fragments() {
    use crate::PreviewPart;

    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap();
    let turn = db.begin_turn(&session.id, "ask", model(), None).unwrap();
    let mut writer = DraftWriter::open(&db, turn.invocation).unwrap();
    let deltas = [
        text("m", "answer"),
        tool("m", 0, None, "{"),
        output("m", "id", "stdout"),
    ];
    let segments = writer.append(&deltas).unwrap();
    for ((segment, delta), part) in segments.iter().zip(&deltas).zip([
        PreviewPart::Text,
        PreviewPart::Arguments(0),
        PreviewPart::Output("id"),
    ]) {
        let fragment = delta.fragment().unwrap();
        let stored_key = fragment.part.into_owned();
        assert_eq!(stored_key.as_deref(), part);
        assert!(segment.matches_receipt(&fragment).unwrap());
    }
    assert!(!segments[0].same_stream(&text("m2", "answer").fragment().unwrap()));
    assert!(segments[1].same_stream(&tool("m", 0, Some("id"), "}").fragment().unwrap()));
    assert!(!segments[1].same_stream(&deltas[2].fragment().unwrap()));
    assert!(!segments[2].same_stream(&output("m", "other", "stdout").fragment().unwrap()));

    let mut next = output("m", "id", "stderr");
    assert!(segments[2].same_stream(&next.fragment().unwrap()));
    assert!(
        !segments[2]
            .matches_receipt(&next.fragment().unwrap())
            .unwrap()
    );
    let PreviewDelta::ToolOutput { delta } = &mut next else {
        unreachable!()
    };
    delta.context.name = "other tool".into();
    delta.value = "stdout".into();
    assert!(segments[2].same_stream(&next.fragment().unwrap()));
    assert!(
        !segments[2]
            .matches_receipt(&next.fragment().unwrap())
            .unwrap()
    );
}

fn chunk_count(path: &Path) -> i64 {
    diesel::select(sql::<sql_types::BigInt>(
        "(SELECT count(*) FROM preview_chunks)",
    ))
    .get_result(&mut storage::connect(path).unwrap())
    .unwrap()
}

#[test]
fn recovered_drafts_survive_later_turns_without_entering_requests_or_audit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let db = ChatDatabase::open(&path).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let first = db
        .begin_turn(&session, "first question", model(), None)
        .unwrap()
        .invocation;
    let mut writer = DraftWriter::open(&db, first.clone()).unwrap();
    let first_frame = writer
        .append(&[
            text("a", "A\0é"),
            tool("a", u64::MAX, None, "{ "),
            tool("b", 0, None, "["),
            text("c", "later"),
            output("a", "late-id", "first snapshot"),
        ])
        .unwrap();
    writer
        .append(&[
            tool("a", u64::MAX, Some("late-id"), ""),
            text("a", " tail"),
            tool("a", u64::MAX, None, "\"key\":"),
            output("a", "late-id", "last snapshot"),
        ])
        .unwrap();
    assert_eq!(first_frame[0].text.load().unwrap(), "A\0é");
    assert_eq!(first_frame[1].text.load().unwrap(), "{ ");
    assert_eq!(first_frame[4].text.load().unwrap(), "first snapshot");
    assert_eq!(chunk_count(&path), 7, "only the latest snapshot is stored");
    assert!(
        db.display_page(&session, 10, None).unwrap().messages[0]
            .unfinished
            .is_empty()
    );
    drop((first_frame, writer, db));

    let db = ChatDatabase::open(&path).unwrap();
    assert_eq!(db.turn(&first.turn_id).unwrap().state, "interrupted");
    let retry = db
        .begin_turn(&session, "retry question", model(), Some(first.turn_id))
        .unwrap();
    assert_eq!(retry.request.messages.len(), 1);
    assert_eq!(retry.request.prompt().unwrap(), "retry question");
    let mut writer = DraftWriter::open(&db, retry.invocation.clone()).unwrap();
    writer.append(&[text("a", "retry prefix")]).unwrap();
    db.fail_turn(retry.invocation, "cancelled", "stopped")
        .unwrap();
    let next = db
        .begin_turn(&session, "next question", model(), None)
        .unwrap();
    db.complete_turn(next.invocation, ConversationResult::assistant("final"))
        .unwrap();
    drop((writer, db));

    let db = ChatDatabase::open(path).unwrap();
    let page = db.display_page(&session, 10, None).unwrap();
    let [one, two, three, four] = page.messages.as_slice() else {
        panic!("expected four audit rows");
    };
    assert_eq!(one.turn_state, "interrupted");
    assert_eq!(
        one.unfinished
            .iter()
            .map(|s| s.text.load().unwrap())
            .collect::<Vec<_>>(),
        ["A\0é tail", "{ \"key\":", "[", "later", "last snapshot"]
    );
    assert_eq!(
        one.unfinished[4].output.as_ref().unwrap().tool_call_id,
        "late-id"
    );
    let call = one.unfinished[1].tool.as_ref().unwrap();
    assert_eq!(
        (call.index, call.id.as_deref(), call.name.as_deref()),
        (u64::MAX, Some("late-id"), Some("lookup"))
    );
    assert_eq!(two.turn_state, "cancelled");
    assert_eq!(two.unfinished[0].text.load().unwrap(), "retry prefix");
    assert!(three.unfinished.is_empty() && four.unfinished.is_empty());
    assert_eq!(db.messages(&session, 10, None).unwrap().messages.len(), 4);
    assert_eq!(db.model_context(&session).unwrap().messages.len(), 2);
    assert!(db.call(&first.call_id).unwrap().terminal_result.is_none());
}

#[test]
fn page_turns_keep_usage_and_unfinished_output_with_their_own_turn() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    assert_eq!(
        db.display_page(&session, 2, None).unwrap().turns().count(),
        0
    );
    let first = db
        .begin_turn(&session, "first", model(), None)
        .unwrap()
        .invocation;
    let mut reply = ConversationResult::assistant("saved");
    reply.usages =
        serde_json::from_value(json!([{"call_id":"answer", "model":"fixture"}])).unwrap();
    db.complete_turn(first.clone(), reply).unwrap();
    let second = db
        .begin_turn(&session, "second", model(), None)
        .unwrap()
        .invocation;
    DraftWriter::open(&db, second.clone())
        .unwrap()
        .append(&[text("m", "partial")])
        .unwrap();
    db.fail_turn(second.clone(), "cancelled", "stopped")
        .unwrap();

    // Start inside the first turn, so the first prompt is not part of this page.
    let page = db.display_page(&session, 2, Some(0)).unwrap();
    let mut turns = page.turns();
    let saved = turns.next().unwrap();
    assert_eq!(saved.id, first.turn_id);
    assert_eq!(saved.records.len(), 1);
    assert_eq!(saved.records[0].sequence, 1);
    assert_eq!(saved.usages.unwrap()[0].call_id, "answer");
    assert!(saved.unfinished.is_empty());
    let stopped = turns.next().unwrap();
    assert_eq!(stopped.id, second.turn_id);
    assert_eq!(stopped.state, "cancelled");
    assert_eq!(stopped.unfinished[0].text.load().unwrap(), "partial");
    assert!(turns.next().is_none());
}

#[test]
fn failed_completion_removes_only_replaced_segments_and_attaches_the_rest_to_the_actual_tail() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let inv = db
        .begin_turn(&session, "question", model(), None)
        .unwrap()
        .invocation;
    let mut writer = DraftWriter::open(&db, inv.clone()).unwrap();
    writer
        .append(&[
            text("completed", "postprocessed"),
            text("partial", "saved"),
            text("unknown", "unrepresented"),
            tool("partial", 0, Some("covered"), "{ \"preview\":"),
            tool("partial", 1, None, "["),
            output("partial", "covered", "superseded"),
            output("completed", "pending", "no tool result yet"),
        ])
        .unwrap();
    let mut result = ConversationResult::append(serde_json::from_value(json!([
        {"role":"assistant","content":"saved text","tool_calls":[{"id":"covered","name":"lookup","arguments":{"canonical":true}}]},
        {"role":"tool","tool_call_id":"covered","content":"value"}
    ])).unwrap());
    result.status = "failed".into();
    result.error = Some("provider failed".into());
    result.usages = serde_json::from_value(json!([{"call_id":"completed","model":"fixture"},{"call_id":"partial","model":"fixture","error":"provider failed"}])).unwrap();
    db.complete_turn(inv.clone(), result.clone()).unwrap();
    db.complete_turn(inv, result).unwrap();
    assert_eq!(chunk_count(db.path()), 3);
    let page = db.display_page(&session, 2, None).unwrap();
    assert!(
        page.messages
            .iter()
            .all(|record| record.unfinished.is_empty())
    );
    let Message::Assistant { tools, .. } = &page.messages[1].message else {
        panic!("expected a canonical call");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&tools[0].arguments.load().unwrap()).unwrap(),
        json!({"canonical":true})
    );
    let tail = db
        .display_page(&session, 1, Some(page.messages[1].sequence))
        .unwrap();
    let parts = &tail.messages[0].unfinished;
    assert_eq!(
        parts
            .iter()
            .map(|s| s.text.load().unwrap())
            .collect::<Vec<_>>(),
        ["unrepresented", "[", "no tool result yet"]
    );
    assert!(parts[1].tool.as_ref().unwrap().id.is_none());
    assert_eq!(db.model_context(&session).unwrap().revision, 0);
}

#[test]
fn draft_batches_and_save_only_settlement_roll_back_without_publishing_partial_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let inv = db
        .begin_turn(&session, "question", model(), None)
        .unwrap()
        .invocation;
    let mut conn = storage::connect(db.path()).unwrap();
    let mut writer = DraftWriter::open(&db, inv.clone()).unwrap();
    let original = writer.append(&[text("m", "first")]).unwrap();
    let mut foreign = inv.clone();
    foreign.call_id = "unrelated".into();
    assert!(matches!(
        DraftWriter::open(&db, foreign)
            .unwrap()
            .append(&[text("m", "no")]),
        Err(ChatError::Conflict { .. })
    ));
    conn.batch_execute("CREATE TRIGGER reject_chunk BEFORE INSERT ON preview_chunks WHEN NEW.value = 'blocked' BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
    assert!(matches!(
        writer.append(&[text("new", "unsaved"), text("m", "blocked")]),
        Err(ChatError::Database {
            operation: "append turn preview",
            ..
        })
    ));
    assert!(
        writer
            .append(&[text("m", "another"), text("m", "")])
            .is_err()
    );
    assert_eq!(chunk_count(db.path()), 1);
    let full = writer.append(&[text("m", " last")]).unwrap();
    writer.seal().unwrap();
    let result = ConversationResult::assistant("canonical");
    conn.batch_execute("CREATE TRIGGER reject_settlement BEFORE UPDATE OF terminal_result ON model_calls BEGIN SELECT RAISE(ABORT, 'save failed'); END;").unwrap();
    assert!(db.complete_turn(inv.clone(), result.clone()).is_err());
    assert_eq!(chunk_count(db.path()), 2);
    assert_eq!(db.messages(&session, 10, None).unwrap().messages.len(), 1);
    assert_eq!(db.turn(&inv.turn_id).unwrap().state, "running");
    conn.batch_execute("DROP TRIGGER reject_settlement")
        .unwrap();
    db.save_recovered(crate::UncommittedCompletion {
        database_path: db.path().to_owned(),
        completion: crate::Completion {
            invocation: inv,
            result,
        },
    })
    .unwrap();
    assert_eq!(chunk_count(db.path()), 0);
    assert_eq!(db.messages(&session, 10, None).unwrap().messages.len(), 2);
    assert_eq!(original[0].text.load().unwrap(), "first");
    assert_eq!(full[0].text.load().unwrap(), "first last");
}

#[test]
fn unreadable_unfinished_text_does_not_block_an_authoritative_failure_result() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let inv = db
        .begin_turn(&session, "question", model(), None)
        .unwrap()
        .invocation;
    DraftWriter::open(&db, inv.clone())
        .unwrap()
        .append(&[text("m", "lost"), text("m", " tail")])
        .unwrap();
    storage::connect(db.path())
        .unwrap()
        .batch_execute("DELETE FROM preview_chunks WHERE end_byte = 4")
        .unwrap();
    let mut result = ConversationResult::assistant("recorded");
    result.status = "failed".into();
    result.error = Some("stopped".into());
    db.complete_turn(inv, result).unwrap();
    let page = db.display_page(&session, 10, None).unwrap();
    assert_eq!(
        page.messages[1].message.content().load().unwrap(),
        "recorded"
    );
    assert!(matches!(
        page.messages[1].unfinished[0].text.load(),
        Err(ChatError::Invalid {
            field: "turn preview",
            ..
        })
    ));
}

#[test]
fn display_range_validates_bounds_and_marks_only_actual_turn_ends() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let first = db
        .begin_turn(&session, "first", model(), None)
        .unwrap()
        .invocation;
    let mut reply = ConversationResult::append(
        serde_json::from_value(json!([
            {"role":"assistant", "content":"step 1", "tool_calls":[{"id":"t1", "name":"read", "arguments":{}}]},
            {"role":"tool", "tool_call_id":"t1", "content":"ok"},
            {"role":"assistant", "content":"final"}
        ]))
        .unwrap(),
    );
    reply.usages =
        serde_json::from_value(json!([{"call_id":"answer", "model":"fixture"}])).unwrap();
    db.complete_turn(first.clone(), reply).unwrap();
    let failed = db
        .begin_turn(&session, "second", model(), None)
        .unwrap()
        .invocation;
    DraftWriter::open(&db, failed.clone())
        .unwrap()
        .append(&[text("m", "partial")])
        .unwrap();
    let mut partial_fail = ConversationResult::assistant("before fail");
    partial_fail.status = "failed".into();
    partial_fail.error = Some("stopped".into());
    db.complete_turn(failed.clone(), partial_fail).unwrap();

    for bad in [
        -1..1,
        Range { start: 3, end: 2 },
        0..(crate::session::MAX_PAGE_SIZE as i64 + 1),
    ] {
        assert!(matches!(
            db.display_range(&session, bad),
            Err(ChatError::Invalid {
                field: "history range",
                ..
            })
        ));
    }
    let empty = db.display_range(&session, 2..2).unwrap();
    assert_eq!(empty.range, 2..2);
    assert!(empty.messages.is_empty());

    // Prefix slice of turn 1: none of seq 0..3 is the turn's last record.
    let prefix = db.display_range(&session, 0..3).unwrap();
    assert_eq!(prefix.range, 0..3);
    assert!(prefix.messages.iter().all(|record| !record.ends_turn));
    assert!(!prefix.turns().next().unwrap().ends_turn);

    // Tail slice covering the end of turn 1 (seq 3) and only the prompt of turn 2 (seq 4).
    let middle = db.display_range(&session, 3..5).unwrap();
    let middle_slices: Vec<_> = middle.turns().collect();
    assert!(middle.messages[0].ends_turn);
    assert!(middle_slices[0].ends_turn);
    assert!(!middle.messages[1].ends_turn);
    assert!(!middle_slices[1].ends_turn);
    assert!(middle.messages[1].unfinished.is_empty());

    // Final record of turn 2 (seq 5) owns ends_turn and the unfinished draft.
    let tail = db.display_range(&session, 5..6).unwrap();
    assert!(tail.messages[0].ends_turn);
    assert!(tail.turns().next().unwrap().ends_turn);
    assert_eq!(
        tail.messages[0].unfinished[0].text.load().unwrap(),
        "partial"
    );

    // Joined pages can hold a prefix indexed while running before the settled tail.
    let third = db
        .begin_turn(&session, "third", model(), None)
        .unwrap()
        .invocation;
    let mut running = db.display_range(&session, 6..7).unwrap();
    assert_eq!(running.messages[0].turn_state, "running");
    assert!(running.messages[0].ends_turn);
    assert!(running.messages[0].usages.is_none());
    assert!(running.messages[0].compaction.is_none());
    let mut settled = ConversationResult::assistant("done");
    settled.update = crate::MessageUpdate::ReplaceContext {
        context_messages: serde_json::from_value(json!([
            {"role":"user", "content":"summary", "metadata":{"compaction":{"tokens_before":4200}}},
            {"role":"assistant", "content":"done"}
        ]))
        .unwrap(),
        display_messages: serde_json::from_value(json!([
            {"role":"assistant", "content":"step", "tool_calls":[{"id":"t2", "name":"read", "arguments":{}}]},
            {"role":"tool", "tool_call_id":"t2", "content":"ok"},
            {"role":"assistant", "content":"done"}
        ]))
        .unwrap(),
    };
    settled.usages = serde_json::from_value(json!([
        {"call_id":"compact", "model":"fixture", "attribution":{"purpose":"compaction"}},
        {"call_id":"third-call", "model":"fixture"}
    ]))
    .unwrap();
    db.complete_turn(third.clone(), settled).unwrap();
    let mid = db.display_range(&session, 7..8).unwrap();
    running.range.end = mid.range.end;
    running.messages.extend(mid.messages);
    // The joined prefix still carries its stale ends_turn = true, so TurnSlice must follow the tail.
    let partial = running.turns().next().unwrap();
    assert!(!partial.ends_turn);
    assert_eq!(partial.state, "succeeded");
    assert_eq!(partial.usages.unwrap()[1].call_id, "third-call");
    assert_eq!(
        partial.compaction,
        Some(CompactionStatus::Checkpoint {
            tokens_before: Some(4200)
        })
    );
    let end = db.display_range(&session, 8..10).unwrap();
    running.range.end = end.range.end;
    running.messages.extend(end.messages);
    let slice = running.turns().next().unwrap();
    assert_eq!(slice.id, third.turn_id);
    assert_eq!(slice.state, "succeeded");
    assert!(slice.ends_turn);
    assert!(slice.records.last().unwrap().ends_turn);
}

#[test]
fn display_range_and_page_cover_sparse_holes_clamp_future_sequences_and_reuse_reader() {
    let dir = tempfile::tempdir().unwrap();
    let db = ChatDatabase::open(dir.path().join("chat.sqlite")).unwrap();
    let session = db.create_session("default", None, None).unwrap().id;
    let first = db
        .begin_turn(&session, "first", model(), None)
        .unwrap()
        .invocation;
    db.complete_turn(first.clone(), ConversationResult::assistant("one"))
        .unwrap();
    let second = db
        .begin_turn(&session, "second", model(), None)
        .unwrap()
        .invocation;
    db.complete_turn(second.clone(), ConversationResult::assistant("two"))
        .unwrap();

    // Missing session fails even when the requested interval is empty.
    assert!(matches!(
        db.display_range("missing-session", 0..0),
        Err(ChatError::SessionMissing { .. })
    ));

    // Requests extending past next_sequence are clamped so future sequences are not claimed as holes.
    let clamped = db.display_range(&session, 0..50).unwrap();
    assert_eq!(clamped.range, 0..4);
    assert_eq!(clamped.messages.len(), 4);
    let future = db.display_range(&session, 10..20).unwrap();
    assert_eq!(future.range, 4..4);
    assert!(future.messages.is_empty());

    // Create an interior hole at seq 1..3 and a trailing hole at seq 4..7.
    let mut conn = storage::connect(db.path()).unwrap();
    conn.batch_execute(
        "DELETE FROM messages WHERE sequence IN (1, 2);
         UPDATE sessions SET next_sequence = 7;",
    )
    .unwrap();
    drop(conn);

    let hole_only = db.display_range(&session, 1..3).unwrap();
    assert_eq!(hole_only.range, 1..3);
    assert!(hole_only.messages.is_empty());

    let across_hole = db.display_range(&session, 0..6).unwrap();
    assert_eq!(across_hole.range, 0..6);
    assert_eq!(
        across_hole
            .messages
            .iter()
            .map(|r| r.sequence)
            .collect::<Vec<_>>(),
        vec![0, 3]
    );

    let trailing = db.display_range(&session, 4..50).unwrap();
    assert_eq!(trailing.range, 4..7);
    assert!(trailing.messages.is_empty());

    // display_page stops at last.sequence + 1 when limit is reached, and covers trailing holes otherwise.
    let limited = db.display_page(&session, 1, None).unwrap();
    assert_eq!(limited.range, 0..1);
    assert_eq!(limited.messages.len(), 1);

    let tail_with_hole = db.display_page(&session, 10, Some(0)).unwrap();
    assert_eq!(tail_with_hole.range, 1..7);
    assert_eq!(
        tail_with_hole
            .messages
            .iter()
            .map(|r| r.sequence)
            .collect::<Vec<_>>(),
        vec![3]
    );

    let hole_page = db.display_page(&session, 10, Some(3)).unwrap();
    assert_eq!(hole_page.range, 4..7);
    assert!(hole_page.messages.is_empty());

    let past_page = db.display_page(&session, 10, Some(20)).unwrap();
    assert_eq!(past_page.range, 7..7);
    assert!(past_page.messages.is_empty());

    // display_range, display_page, and display_reply all reuse the same query-only SQLite reader.
    let first_reader = db.display_reader.lock().unwrap().clone().unwrap();
    let _ = db.display_page(&session, 10, None).unwrap();
    let _ = db.display_reply(&second, 1).unwrap();
    let _ = db.display_range(&session, 0..7).unwrap();
    let later_reader = db.display_reader.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&first_reader.0, &later_reader.0));
}
