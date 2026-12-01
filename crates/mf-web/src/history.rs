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
    let mut records = db
        .display_page(&session.id, limit, Some(start - 1))?
        .messages
        .into_iter()
        .peekable();
    let mut footer = None;
    while let Some(record) = records.next() {
        if record.sequence >= end {
            break;
        }
        let turn_end = records
            .peek()
            .is_none_or(|next| next.turn_id != record.turn_id);
        if let Some(usages) = record.usages {
            footer = turn_footer(&usages);
        }
        // The active submission and its best-effort preview have a separate presentation lane.
        if Some(record.turn_id.as_str()) == running {
            continue;
        }
        let text = clipped(record.message.content().load()?);
        let mut calls = Vec::new();
        let speaker = match record.message {
            display::Message::User { placement, .. } => match placement {
                display::UserPlacement::Prompt => Speaker::User,
                display::UserPlacement::Steering => Speaker::Steering,
                display::UserPlacement::Queued => Speaker::Queued,
            },
            display::Message::System(_) => Speaker::System,
            display::Message::Assistant { tools, .. } => {
                for tool in tools {
                    calls.push(Tool {
                        id: tool.id,
                        name: tool.name,
                        arguments: clipped(tool.arguments.load()?),
                    });
                }
                Speaker::Assistant
            }
            display::Message::ToolResult { id, .. } => Speaker::Tool { id },
        };
        page.items.push(Row {
            footer: if turn_end { footer.take() } else { None },
            sequence: record.sequence,
            id: record.id.to_string(),
            turn: record.turn_id,
            text,
            calls,
            speaker,
        });
    }
    Ok(page)
}
