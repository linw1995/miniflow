use mf_chat::{
    CallUsage, ChatDatabase, ChatError, display,
    performance::{CallSummary, FULL_FOOTER_COLUMNS},
};
use mf_web_protocol::{HISTORY_BLOCK, History, HistoryBlock, Row, Speaker, Tool, TurnFooter};

const DISPLAY_BYTES: usize = 16 * 1024;

pub fn clipped(mut text: String) -> String {
    if text.len() > DISPLAY_BYTES {
        text.truncate(text.floor_char_boundary(DISPLAY_BYTES));
        text.push_str("\n[display truncated]");
    }
    text
}

/// The footer the terminal surface shows for these calls, so both surfaces read the same text.
pub fn turn_footer(usages: &[CallUsage]) -> Option<TurnFooter> {
    let summary = CallSummary::conversation(usages);
    (summary.calls() > 0).then(|| TurnFooter {
        full: summary.line(u16::MAX),
        compact: summary.line(0),
        wide_at: FULL_FOOTER_COLUMNS,
    })
}

/// Read one fixed block of stored records, filtered to the presentation the live turn defers.
pub fn load(
    db: &ChatDatabase,
    session: &mf_chat::Session,
    block: HistoryBlock,
    running: Option<&str>,
) -> Result<History, ChatError> {
    let tail = session.next_sequence;
    let (index, start, end) = match block {
        HistoryBlock::Tail => {
            let index = (tail.max(1) - 1).div_euclid(HISTORY_BLOCK);
            (index, index * HISTORY_BLOCK, tail)
        }
        HistoryBlock::At(index) => (
            index,
            index * HISTORY_BLOCK,
            (index + 1).saturating_mul(HISTORY_BLOCK).min(tail),
        ),
    };
    let mut page = History {
        index,
        start,
        end,
        items: Vec::new(),
    };
    // Negative or past-the-tail blocks have no stored records.
    if index < 0 || start >= end {
        return Ok(page);
    }
    // A lookahead header distinguishes a turn boundary from a block boundary. Its body is never loaded.
    let limit = (end - start + i64::from(end < tail)) as usize;
    let records = db.display_page(&session.id, limit, Some(start - 1))?;
    // The active submission and its best-effort preview have a separate presentation lane.
    for turn in records.turns().filter(|turn| Some(turn.id) != running) {
        let last = turn.records.last().unwrap().sequence;
        for record in turn.records.iter().take_while(|r| r.sequence < end) {
            let footer = if record.sequence == last {
                turn.usages.and_then(turn_footer)
            } else {
                None
            };
            page.items.push(row(record, footer)?);
        }
    }
    Ok(page)
}

fn row(record: &display::Record, footer: Option<TurnFooter>) -> Result<Row, ChatError> {
    let mut calls = Vec::new();
    let speaker = match &record.message {
        display::Message::User { placement, .. } => match placement {
            display::UserPlacement::Prompt => Speaker::User,
            display::UserPlacement::Steering => Speaker::Steering,
            display::UserPlacement::Queued => Speaker::Queued,
        },
        display::Message::System(_) => Speaker::System,
        display::Message::Assistant { tools, .. } => {
            for tool in tools {
                calls.push(Tool {
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                    arguments: clipped(tool.arguments.load()?),
                });
            }
            Speaker::Assistant
        }
        display::Message::ToolResult { id, .. } => Speaker::Tool { id: id.clone() },
    };
    Ok(Row {
        sequence: record.sequence,
        id: record.id.to_string(),
        turn: record.turn_id.clone(),
        text: clipped(record.message.content().load()?),
        calls,
        speaker,
        footer,
    })
}
