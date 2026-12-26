//! Turn-scoped host implementation of interactive tool-call confirmation (`callback:tool_confirmation`).

use crate::{ChatError, Invocation, error::*};
use mf_runtime::{
    ValueRef, WorkflowArguments,
    callback::{CallbackReply, HostCallback},
};
use serde_json::Value;
use snafu::{OptionExt, ResultExt};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

pub const CALLBACK_NAME: &str = "tool_confirmation";

const WAIT_SLICE: Duration = Duration::from_millis(50);

/// A pending interactive confirmation request awaiting user approval or denial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolConfirmationRequest {
    pub id: String,
    pub invocation: Invocation,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub decision: String,
    pub risk_level: String,
    pub user_authorization: String,
    pub rationale: String,
}

/// User decision resolving a pending confirmation request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolConfirmationDecision {
    pub approved: bool,
    pub reason: String,
}

struct PendingSlot {
    request: ToolConfirmationRequest,
    decision: Option<ToolConfirmationDecision>,
}

#[derive(Default)]
struct State {
    closed: bool,
    next_id: u64,
    pending: Vec<PendingSlot>,
}

struct Inner {
    invocation: Invocation,
    state: Mutex<State>,
    changed: Condvar,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Turn-scoped broker matching `callback:tool_confirmation` calls with interactive user decisions.
#[derive(Clone)]
pub struct ToolConfirmationInbox {
    inner: Arc<Inner>,
}

impl ToolConfirmationInbox {
    pub fn new(invocation: Invocation) -> Self {
        Self {
            inner: Arc::new(Inner {
                invocation,
                state: Mutex::default(),
                changed: Condvar::new(),
                on_change: None,
            }),
        }
    }

    pub fn with_on_change(
        invocation: Invocation,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                invocation,
                state: Mutex::default(),
                changed: Condvar::new(),
                on_change: Some(Arc::new(on_change)),
            }),
        }
    }

    pub fn invocation(&self) -> &Invocation {
        &self.inner.invocation
    }

    /// Snapshot of currently unresolved confirmation requests in FIFO order.
    pub fn pending(&self) -> Vec<ToolConfirmationRequest> {
        self.inner
            .state
            .lock()
            .unwrap()
            .pending
            .iter()
            .filter(|slot| slot.decision.is_none())
            .map(|slot| slot.request.clone())
            .collect()
    }

    /// Resolve a pending confirmation request by ID. Returns `false` if absent or already resolved.
    pub fn resolve(&self, id: &str, approved: bool, reason: String) -> bool {
        let resolved = {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(slot) = state
                .pending
                .iter_mut()
                .find(|slot| slot.request.id == id && slot.decision.is_none())
            {
                slot.decision = Some(ToolConfirmationDecision { approved, reason });
                true
            } else {
                false
            }
        };
        if resolved {
            self.inner.changed.notify_all();
            self.notify_changed();
        }
        resolved
    }

    /// Close this inbox and wake any waiting callbacks so they fail closed.
    pub fn close(&self) {
        let had_pending = {
            let mut state = self.inner.state.lock().unwrap();
            state.closed = true;
            let had = state.pending.iter().any(|slot| slot.decision.is_none());
            for slot in &mut state.pending {
                if slot.decision.is_none() {
                    slot.decision = Some(ToolConfirmationDecision {
                        approved: false,
                        reason: "Turn ended before user confirmed tool execution.".to_owned(),
                    });
                }
            }
            had
        };
        self.inner.changed.notify_all();
        if had_pending {
            self.notify_changed();
        }
    }

    pub fn callback(&self) -> HostCallback {
        let inbox = self.clone();
        HostCallback::new(move |args, cancellation| {
            let request = decode_request(&inbox.inner.invocation, args)
                .boxed()
                .context(mf_runtime::callback::HandlerSnafu)?;

            let id = {
                let mut state = inbox.inner.state.lock().unwrap();
                if state.closed {
                    return Ok(reply_decision(ToolConfirmationDecision {
                        approved: false,
                        reason: "Turn ended before user confirmed tool execution.".to_owned(),
                    }));
                }
                state.next_id += 1;
                let id = format!(
                    "{}:{}:confirm-{}",
                    inbox.inner.invocation.turn_id, inbox.inner.invocation.call_id, state.next_id
                );
                let mut req = request;
                req.id = id.clone();
                state.pending.push(PendingSlot {
                    request: req,
                    decision: None,
                });
                id
            };
            inbox.notify_changed();

            let mut guard = inbox.inner.state.lock().unwrap();
            loop {
                if let Some(pos) = guard.pending.iter().position(|slot| slot.request.id == id)
                    && let Some(decision) = guard.pending[pos].decision.take()
                {
                    guard.pending.remove(pos);
                    drop(guard);
                    inbox.notify_changed();
                    return Ok(reply_decision(decision));
                }
                if let Some(err) = cancellation.failure() {
                    if let Some(pos) = guard.pending.iter().position(|slot| slot.request.id == id) {
                        guard.pending.remove(pos);
                    }
                    drop(guard);
                    inbox.notify_changed();
                    return Err(err.into());
                }
                let (next_guard, _) = inbox.inner.changed.wait_timeout(guard, WAIT_SLICE).unwrap();
                guard = next_guard;
            }
        })
    }

    fn notify_changed(&self) {
        if let Some(cb) = &self.inner.on_change {
            cb();
        }
    }
}

fn reply_decision(decision: ToolConfirmationDecision) -> CallbackReply {
    CallbackReply::from(
        [
            ("approved".into(), ValueRef::from(decision.approved)),
            ("reason".into(), ValueRef::from(decision.reason)),
        ]
        .into_iter()
        .collect::<mf_runtime::FlowOutputs>(),
    )
}

fn arg<'a>(args: &'a WorkflowArguments, name: &str) -> Option<&'a ValueRef> {
    args.0
        .get(&format!("params.{name}"))
        .or_else(|| args.0.get(name))
}

fn require_string(args: &WorkflowArguments, name: &'static str) -> Result<String, ChatError> {
    arg(args, name)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .context(InvalidSnafu {
            field: name,
            reason: "tool_confirmation callback requires a string argument",
        })
}

fn decode_request(
    invocation: &Invocation,
    args: &WorkflowArguments,
) -> Result<ToolConfirmationRequest, ChatError> {
    let tool_call_id = require_string(args, "tool_call_id")?;
    let tool_name = require_string(args, "tool_name")?;
    let arguments = arg(args, "arguments")
        .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
        .unwrap_or_else(|| Value::Object(Default::default()));
    let decision = require_string(args, "decision")?;
    let risk_level = require_string(args, "risk_level")?;
    let user_authorization = require_string(args, "user_authorization")?;
    let rationale = require_string(args, "rationale")?;
    Ok(ToolConfirmationRequest {
        id: String::new(),
        invocation: invocation.clone(),
        tool_call_id,
        tool_name,
        arguments,
        decision,
        risk_level,
        user_authorization,
        rationale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{StreamCancellation, WorkflowArguments};
    use serde_json::json;

    fn sample_args() -> WorkflowArguments {
        WorkflowArguments::try_from(json!({
            "params.tool_call_id": "call-1",
            "params.tool_name": "bash",
            "params.arguments": {"command": "git reset --soft HEAD~1"},
            "params.decision": "ask_user",
            "params.risk_level": "medium",
            "params.user_authorization": "implied",
            "params.rationale": "Modifies git HEAD."
        }))
        .unwrap()
    }

    #[test]
    fn resolves_approved_and_denied_requests_and_respects_cancellation() {
        let invocation = Invocation::new("s1");
        let inbox = ToolConfirmationInbox::new(invocation.clone());
        assert_eq!(inbox.invocation(), &invocation);
        let cb = inbox.callback();
        let inbox_thread = inbox.clone();

        let handle = std::thread::spawn(move || {
            cb.call(&sample_args(), &StreamCancellation::default())
                .unwrap()
                .delivered()
        });

        let req = loop {
            let pending = inbox_thread.pending();
            if let Some(first) = pending.into_iter().next() {
                break first;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(req.tool_name, "bash");
        assert_eq!(req.decision, "ask_user");
        assert_eq!(req.risk_level, "medium");
        assert!(inbox_thread.resolve(&req.id, true, "User approved".into()));
        assert!(!inbox_thread.resolve(&req.id, false, "Duplicate".into()));

        let outputs = handle.join().unwrap();
        assert_eq!(outputs["approved"], json!(true));
        assert_eq!(outputs["reason"], json!("User approved"));
        assert!(inbox.pending().is_empty());

        // Cancelling while waiting removes the pending request and returns an error.
        let cb_cancel = inbox.callback();
        let cancel = StreamCancellation::default();
        let cancel_worker = cancel.clone();
        let handle_cancel =
            std::thread::spawn(move || cb_cancel.call(&sample_args(), &cancel_worker));
        while inbox.pending().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel(
            mf_runtime::StreamExecutionSnafu {
                message: "cancelled while awaiting confirmation",
            }
            .build(),
        );
        assert!(handle_cancel.join().unwrap().is_err());
        assert!(inbox.pending().is_empty());

        // Closing while waiting fails closed.
        let cb2 = inbox.callback();
        let inbox_close = inbox.clone();
        let handle2 = std::thread::spawn(move || {
            cb2.call(&sample_args(), &StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        while inbox_close.pending().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        inbox_close.close();
        let outputs2 = handle2.join().unwrap();
        assert_eq!(outputs2["approved"], json!(false));

        // Invoking after close fails closed immediately.
        let after_close = inbox
            .callback()
            .call(&sample_args(), &StreamCancellation::default())
            .unwrap()
            .delivered();
        assert_eq!(after_close["approved"], json!(false));

        // Different turns/invocations never reuse confirmation IDs.
        let other_inbox = ToolConfirmationInbox::new(Invocation::new("s1"));
        let other_cb = other_inbox.callback();
        let other_handle = std::thread::spawn(move || {
            other_cb
                .call(&sample_args(), &StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        let other_req = loop {
            if let Some(first) = other_inbox.pending().into_iter().next() {
                break first;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_ne!(other_req.id, req.id);
        assert!(!other_inbox.resolve(&req.id, true, "stale turn id".into()));
        assert!(other_inbox.resolve(&other_req.id, false, "denied".into()));
        assert_eq!(other_handle.join().unwrap()["approved"], json!(false));
    }
}
