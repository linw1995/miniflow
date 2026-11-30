use mf_chat::{ChatDatabase, ChatError, display};
use mf_web_protocol::{History, ModelCall, Row, Speaker, Tool};

const WINDOW: i64 = 40;
const DISPLAY_BYTES: usize = 16 * 1024;

pub fn clipped(mut text: String) -> String {
    if text.len() > DISPLAY_BYTES {
        text.truncate(text.floor_char_boundary(DISPLAY_BYTES));
        text.push_str("\n[display truncated]");
    }
    text
}

pub fn load(db: &ChatDatabase, session: &str, running: Option<&str>) -> Result<History, ChatError> {
    let end = db.session(session)?.next_sequence;
    let start = (end - WINDOW).max(0);
    let mut items = Vec::new();
    let mut model_calls = Vec::new();
    for record in db
        .display_page(session, WINDOW as usize, Some(start - 1))?
        .messages
    {
        // The active submission and its best-effort preview have a separate presentation lane.
        if Some(record.turn_id.as_str()) == running {
            continue;
        }
        for call in record.usages.into_iter().flatten() {
            model_calls.push(ModelCall {
                turn: record.turn_id.clone(),
                model: call.model,
                purpose: call.attribution.and_then(|a| a.purpose),
                total_tokens: call
                    .usage
                    .and_then(|usage| usage.get("total_tokens").copied())
                    .filter(|n| *n >= 0),
                elapsed_us: call.timing.filter(|t| t.is_valid()).map(|t| t.elapsed_us),
            });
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
        items.push(Row {
            id: record.id.to_string(),
            turn: record.turn_id,
            text,
            calls,
            speaker,
        });
    }
    Ok(History {
        earlier: start > 0,
        items,
        calls: model_calls,
    })
}
