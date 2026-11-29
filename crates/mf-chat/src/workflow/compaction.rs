//! Owns at most one finite MF summary invocation for one admitted conversation call.

use super::CompactionGenerationContext;
use crate::{CallUsage, ChatError, ConversationResult, MessageUpdate, error::*};
use mf_compiler::CompiledWorkflow;
use mf_runtime::{
    CompiledGraph, ExecutionContext, Flow, FlowInvocation, FlowOutputs, NodeRegistry, NodeValue,
    OutputValue, ValueRef, WorkflowArguments, WorkflowRunError,
    callback::{CallbackReply, HostCallback, HostCallbacks},
};
use mf_telemetry::{identity::RunId, observation::Observer};
use snafu::{OptionExt, ResultExt};
use std::sync::{
    Arc, Mutex, TryLockError,
    atomic::{AtomicBool, Ordering},
};

pub const PROJECT: &str = "project_context";
pub const RECOVER: &str = "recover_context";

/// Bind before preparing the user graph, but install state only after admission
/// has resolved the policy and provider. A grant is never reused across jobs.
pub struct Boundaries {
    slot: Arc<Slot>,
    programs: Arc<Programs>,
}

#[derive(Default)]
struct Slot {
    state: Mutex<Option<State>>,
    overlapping: AtomicBool,
}

impl Boundaries {
    pub fn bind(
        compact: &CompiledGraph,
        registry: &NodeRegistry,
        callbacks: &mut HostCallbacks,
    ) -> Result<Self, ChatError> {
        // Use the same authored children as the outer compaction Flow, but give
        // these independent invocations their own observation roots.
        let program = |id: &str| -> Result<Program, ChatError> {
            let child = compact
                .children
                .get(&mf_runtime::DefinitionId::from(id))
                .and_then(|children| children.get("body"))
                .context(InvalidSnafu {
                    field: "Agent compaction",
                    reason: "requires the shared budget and summary children",
                })?;
            let plan = CompiledWorkflow {
                graph: child.clone(),
            };
            let flow = mf_compiler::instantiate_compiled(&plan, registry)?;
            Ok(Program { plan, flow })
        };
        let programs = Arc::new(Programs {
            budget: program("estimate_tokens")?,
            summary: program("run_compaction")?,
        });
        let slot = Arc::new(Slot::default());
        for name in [PROJECT, RECOVER] {
            let slot = slot.clone();
            let callback = HostCallback::new(move |args, cancel| {
                slot.call(name, args, cancel)
                    .boxed()
                    .context(mf_runtime::callback::HandlerSnafu)
            });
            callbacks.insert(name.into(), callback.with_data_frames());
        }
        Ok(Self { slot, programs })
    }

    pub fn enter(
        &self,
        config: &CompactionGenerationContext,
        context: &ExecutionContext,
        observer: &Observer,
    ) -> Result<Active<'_>, ChatError> {
        let admitted = config
            .messages
            .clone()
            .encode()
            .context(ContextValueSnafu)?;
        let settings = &config.context.compaction;
        let runner = CompactFlow {
            programs: self.programs.clone(),
            observer: observer.clone(),
            parent: context.fork_run(context.observation().cloned()),
            parameters: WorkflowArguments(
                [
                    (
                        "params.keep_recent_tokens".into(),
                        settings.keep_recent_tokens.into(),
                    ),
                    (
                        "params.custom_instructions".into(),
                        settings.custom_instructions.clone().into(),
                    ),
                    ("params.model".into(), config.model.clone()),
                    ("params.base_url".into(), config.base_url.clone()),
                    ("params.api_key".into(), config.api_key.clone()),
                ]
                .into(),
            ),
        };
        *self.slot.state.lock().map_err(|_| poisoned())? = Some(State {
            runner,
            admitted,
            hard: settings.context_window - settings.reserve_tokens,
            background: settings.background_tokens,
            last_request: None,
            checkpoint: None,
            pending: None,
            ambiguous: false,
            usages: Vec::new(),
        });
        Ok(Active(&self.slot))
    }
}

impl Slot {
    fn call(
        &self,
        name: &str,
        args: &WorkflowArguments,
        cancel: &mf_runtime::StreamCancellation,
    ) -> Result<CallbackReply, ChatError> {
        let raw = argument(args, "params.messages")?;
        let (port, original) = if name == PROJECT {
            ("messages", raw)
        } else {
            ("outcome", argument(args, "params.outcome")?)
        };
        let reply = |value| CallbackReply::from(FlowOutputs::from([(port.into(), value)]));
        // A joining Flow may help the worker pool and reenter a sibling's site.
        // Never wait on ourselves or guess which branch owns the checkpoint.
        let mut guard = match self.state.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                self.overlapping.store(true, Ordering::Release);
                return Ok(reply(original.clone()));
            }
            Err(TryLockError::Poisoned(_)) => {
                return InvalidSnafu {
                    field: "Agent context callback",
                    reason: "projection state poisoned",
                }
                .fail();
            }
        };
        let Some(state) = guard
            .as_mut()
            .filter(|_| !self.overlapping.load(Ordering::Acquire))
        else {
            return Ok(reply(original.clone()));
        };
        let value = if name == PROJECT {
            state.project(raw, argument(args, "params.usages")?, cancel)?
        } else if original.as_str() == Some("context_overflow") && state.recover(raw, cancel)? {
            "continue".into()
        } else {
            original.clone()
        };
        Ok(reply(if self.overlapping.load(Ordering::Acquire) {
            original.clone()
        } else {
            value
        }))
    }
}

pub struct Active<'a>(&'a Slot);

impl Active<'_> {
    pub fn finish(self, result: &mut ConversationResult, succeeded: bool) -> Result<(), ChatError> {
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| poisoned())?
            .take()
            .context(InvalidSnafu {
                field: "Agent context callback",
                reason: "missing active projection state",
            })?;
        let owns_context = !state.ambiguous
            && !self.0.overlapping.load(Ordering::Acquire)
            && matches!(result.update, MessageUpdate::Append { .. })
            && !result.usages.iter().any(|u| {
                u.attribution.as_ref().and_then(|a| a.purpose.as_deref()) == Some("compaction")
            });
        if succeeded && owns_context {
            state.collect(None)?;
            if let (Some(checkpoint), MessageUpdate::Append { messages }) =
                (&state.checkpoint, &result.update)
            {
                let additions = messages.clone().encode().context(ContextValueSnafu)?;
                let raw = concat(&state.admitted, list(&additions)?).context(InvalidSnafu {
                    field: "Agent compaction",
                    reason: "requires the admitted message list",
                })?;
                if let Some(projected) = checkpoint.project(&raw) {
                    result.update = MessageUpdate::ReplaceContext {
                        context_messages: mf_runtime::InputValue::decode(projected)
                            .context(ContextValueSnafu)?,
                        display_messages: messages.clone(),
                    };
                }
            }
        } else if state.ready() {
            state.collect(None)?;
        }
        result.usages.append(&mut state.usages);
        Ok(())
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        // Dropping the native invocation cancels and joins it, including on
        // backend failure or an abandoned callback reply. Never detach a job.
        let abandoned = self.0.state.lock().ok().and_then(|mut state| state.take());
        drop(abandoned);
    }
}

fn argument<'a>(args: &'a WorkflowArguments, name: &str) -> Result<&'a ValueRef, ChatError> {
    args.0.get(name).context(InvalidSnafu {
        field: "Agent context callback",
        reason: "missing input",
    })
}

fn list(value: &ValueRef) -> Result<&[ValueRef], ChatError> {
    value.as_array().context(InvalidSnafu {
        field: "Agent context callback",
        reason: "expected messages or usages",
    })
}

fn poisoned() -> ChatError {
    InvalidSnafu {
        field: "Agent context callback",
        reason: "projection state poisoned",
    }
    .build()
}

fn concat(prefix: &ValueRef, suffix: &[ValueRef]) -> Option<ValueRef> {
    let prefix = prefix.as_array()?;
    Some(ValueRef::array(prefix.iter().chain(suffix).cloned()))
}

struct Checkpoint {
    raw: ValueRef,
    projected: ValueRef,
}

impl Checkpoint {
    fn project(&self, raw: &ValueRef) -> Option<ValueRef> {
        let suffix = raw.as_array()?.strip_prefix(self.raw.as_array()?)?;
        Some(concat(&self.projected, suffix)?.inherit_secrets([raw]))
    }
}

struct Pending {
    raw: ValueRef,
    invocation: FlowInvocation,
}

struct State {
    runner: CompactFlow,
    admitted: ValueRef,
    hard: i64,
    background: i64,
    last_request: Option<ValueRef>,
    checkpoint: Option<Checkpoint>,
    pending: Option<Pending>,
    ambiguous: bool,
    usages: Vec<CallUsage>,
}

impl State {
    fn working(&self, raw: &ValueRef) -> ValueRef {
        self.checkpoint
            .as_ref()
            .and_then(|c| c.project(raw))
            .unwrap_or_else(|| raw.clone())
    }

    fn ready(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.invocation.is_finished())
    }

    /// Install only a summary of the exact raw prefix submitted. Later tools,
    /// steering and the final answer remain a suffix, never part of that snapshot.
    fn collect(
        &mut self,
        waiting: Option<&mf_runtime::StreamCancellation>,
    ) -> Result<bool, ChatError> {
        let Some(Pending { raw, invocation }) = self.pending.take() else {
            return Ok(false);
        };
        // A supervised runner can exit while its RPC handler waits. Only link
        // cancellation for this wait, not for speculative work after a normal flush.
        let _interrupt = waiting
            .filter(|_| !invocation.is_finished())
            .map(|waiting| {
                let interrupt = Arc::new(super::CancelWorkflow(invocation.cancellation()));
                waiting.register(std::task::Waker::from(Arc::new(InterruptWait(
                    Arc::downgrade(&interrupt),
                ))));
                interrupt
            });
        let mut outputs = invocation.join()?.context(InvalidSnafu {
            field: "Agent compaction",
            reason: "requires a finite summary Flow",
        })?;
        self.usages
            .extend(mf_runtime::decode_input::<Vec<CallUsage>>(
                &mut outputs,
                "usages",
            )?);
        if !mf_runtime::decode_input::<bool>(&mut outputs, "compacted")? {
            return Ok(false);
        }
        let projected: ValueRef = mf_runtime::decode_input(&mut outputs, "messages")?;
        list(&projected)?;
        self.checkpoint = Some(Checkpoint { raw, projected });
        Ok(true)
    }

    fn start(
        &mut self,
        raw: &ValueRef,
        working: ValueRef,
        budget: Budget,
    ) -> Result<(), ChatError> {
        debug_assert!(self.pending.is_none());
        self.pending = Some(Pending {
            raw: raw.clone(),
            invocation: self.runner.start(working, budget)?,
        });
        Ok(())
    }

    fn project(
        &mut self,
        raw: &ValueRef,
        usages: &ValueRef,
        cancel: &mf_runtime::StreamCancellation,
    ) -> Result<ValueRef, ChatError> {
        let latest = list(usages)?.last();
        let messages = list(raw)?;
        // A unique static site can still be invoked on different branches. Do
        // not guess which working copy to compact if its raw history diverges.
        self.ambiguous |= !messages.starts_with(list(&self.admitted)?)
            || self.last_request.as_ref().is_some_and(|last| {
                last.as_array()
                    .is_none_or(|last| !messages.starts_with(last))
            });
        if self.ambiguous {
            return Ok(raw.clone());
        }
        if self.last_request.as_ref() == Some(raw) {
            // Recovery already prepared the retry for this exact input.
            return Ok(self.working(raw));
        }
        self.last_request = Some(raw.clone());
        let installed = self.ready() && self.collect(Some(cancel))?;
        let mut working = self.working(raw);
        // Provider counters for the old projection do not describe a new summary.
        let usage = if installed {
            ValueRef::array([])
        } else {
            ValueRef::array(latest.cloned())
        };
        let mut budget = self.runner.measure(working.clone(), usage)?;
        if budget.tokens_before > self.hard
            && let Some(pending) = &self.pending
        {
            let current = pending.raw == *raw;
            let changed = self.collect(Some(cancel))?;
            working = self.working(raw);
            if current {
                return Ok(working);
            }
            if changed {
                budget = self.runner.measure(working.clone(), ValueRef::array([]))?;
            }
        }
        let must_wait = budget.tokens_before > self.hard;
        if self.pending.is_none()
            && (must_wait
                || (self.background > 0
                    && budget.tokens_before > self.hard.saturating_sub(self.background)))
        {
            self.start(raw, working.clone(), budget)?;
            if must_wait {
                self.collect(Some(cancel))?;
                working = self.working(raw);
            }
        }
        Ok(working)
    }

    fn recover(
        &mut self,
        raw: &ValueRef,
        cancel: &mf_runtime::StreamCancellation,
    ) -> Result<bool, ChatError> {
        if self.ambiguous || self.last_request.as_ref() != Some(raw) {
            return Ok(false);
        }
        let rejected = self.working(raw);
        if let Some(pending) = &self.pending {
            let current = pending.raw == *raw;
            if self.collect(Some(cancel))? && self.working(raw) != rejected {
                return Ok(true);
            }
            if current {
                return Ok(false);
            }
        }
        let budget = self.runner.measure(rejected.clone(), ValueRef::array([]))?;
        self.start(raw, rejected.clone(), budget)?;
        Ok(self.collect(Some(cancel))? && self.working(raw) != rejected)
    }
}

struct InterruptWait(std::sync::Weak<super::CancelWorkflow>);
impl std::task::Wake for InterruptWait {
    fn wake(self: Arc<Self>) {
        if let Some(interrupt) = self.0.upgrade() {
            interrupt.wake();
        }
    }
}

#[derive(NodeValue)]
struct Budget {
    state: ValueRef,
    tokens_before: i64,
}
struct Program {
    plan: CompiledWorkflow,
    flow: Flow,
}
struct Programs {
    budget: Program,
    summary: Program,
}

struct CompactFlow {
    programs: Arc<Programs>,
    parent: ExecutionContext,
    observer: Observer,
    parameters: WorkflowArguments,
}

impl CompactFlow {
    fn context(
        &self,
        program: &Program,
        args: WorkflowArguments,
    ) -> Result<ExecutionContext, ChatError> {
        let _span = self
            .parent
            .observation()
            .map(mf_runtime::RunObservation::enter);
        let observation = program
            .plan
            .start_observation(&self.observer, RunId::new())?;
        let mut context = self.parent.fork_run(Some(observation));
        context.set_workflow_arguments(args);
        Ok(context)
    }

    fn measure(&self, messages: ValueRef, usages: ValueRef) -> Result<Budget, ChatError> {
        let program = &self.programs.budget;
        let args = WorkflowArguments(
            [
                ("params.messages".into(), messages),
                ("params.usages".into(), usages),
            ]
            .into(),
        );
        let mut context = self.context(program, args)?;
        Ok(Budget::from_values(execute(&program.flow, &mut context)?)?)
    }

    fn start(&self, messages: ValueRef, budget: Budget) -> Result<FlowInvocation, ChatError> {
        let program = &self.programs.summary;
        let mut args = self.parameters.clone();
        args.0.extend([
            ("params.messages".into(), messages),
            ("params.tokens_before".into(), budget.tokens_before.into()),
            ("params.state".into(), budget.state),
        ]);
        let context = self.context(program, args)?;
        let flow = program.flow.clone();
        Ok(FlowInvocation::start_body(
            Arc::new(move |ctx, _| execute(&flow, ctx)),
            context,
        )?)
    }
}

fn execute(flow: &Flow, context: &mut ExecutionContext) -> Result<FlowOutputs, WorkflowRunError> {
    let _span = context.observation().map(mf_runtime::RunObservation::enter);
    let options = mf_runtime::RuntimeOptions {
        max_parallel_domains: context.worker_limit(),
    };
    let result = flow.execute_in_context_with_options(context, options);
    if let Some(run) = context.observation_mut() {
        run.finish(result.as_ref().err().map(|e| e as &dyn std::fmt::Display));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hard_boundary_remeasures_the_suffix_after_joining_a_busy_summary() {
        use serde_json::json;
        let registry = NodeRegistry::from_inventory().unwrap();
        let plan = crate::flows::conversation::plan(&registry).unwrap();
        let compact = &plan.graph.children[&mf_runtime::DefinitionId::from("compact")]["body"];
        let programs = Boundaries::bind(compact, &registry, &mut Default::default())
            .unwrap()
            .programs;
        let prefix = ValueRef::from(json!([{"role":"user", "content":"x".repeat(400)}]));
        let summary = ValueRef::from(json!([{"role":"user", "content":"checkpoint"}]));
        let projected = summary.clone();
        let invocation = FlowInvocation::start_body(
            Arc::new(move |_, sink| {
                // The single-slot stream cannot finish before join drains it. This
                // exercises the busy path without relying on network or thread timing.
                for _ in 0..2 {
                    sink.send(FlowOutputs::new().into()).unwrap();
                }
                Ok([
                    ("messages".into(), projected.clone()),
                    ("compacted".into(), true.into()),
                    ("usages".into(), ValueRef::array([])),
                ]
                .into())
            }),
            Default::default(),
        )
        .unwrap();
        let mut state = State {
            runner: CompactFlow {
                programs,
                parent: Default::default(),
                observer: Observer::stderr(0),
                parameters: Default::default(),
            },
            admitted: prefix.clone(),
            hard: 40,
            background: 0,
            last_request: Some(prefix.clone()),
            checkpoint: None,
            pending: Some(Pending {
                raw: prefix.clone(),
                invocation,
            }),
            ambiguous: false,
            usages: vec![],
        };
        let suffix = [ValueRef::from(
            json!({"role":"assistant", "content":"later answer"}),
        )];
        let raw = concat(&prefix, &suffix).unwrap();
        let cancel = Default::default();
        assert_eq!(
            state.project(&raw, &ValueRef::array([]), &cancel).unwrap(),
            concat(&summary, &suffix).unwrap()
        );
        assert!(state.pending.is_none());
        // A sibling diverging from the submitted prefix must not receive it or authorize a retry.
        assert_eq!(
            state
                .project(&summary, &ValueRef::array([]), &cancel)
                .unwrap(),
            summary
        );
        assert!(!state.recover(&raw, &cancel).unwrap());
    }

    #[test]
    fn reentrant_context_callbacks_return_the_original_input_without_waiting() {
        let slot = Slot::default();
        let messages =
            ValueRef::from(serde_json::json!([{"role":"user", "content":"private prefix"}]))
                .into_secret();
        let args = WorkflowArguments(
            [
                ("params.messages".into(), messages.clone()),
                ("params.outcome".into(), "context_overflow".into()),
            ]
            .into(),
        );
        let project = || {
            slot.call(PROJECT, &args, &Default::default())
                .unwrap()
                .delivered()
        };
        assert!(project()["messages"].ptr_eq(&messages));
        let guard = slot.state.lock().unwrap();
        assert!(project()["messages"].ptr_eq(&messages));
        drop(guard);
        assert!(slot.overlapping.load(Ordering::Acquire));
        assert_eq!(
            slot.call(RECOVER, &args, &Default::default())
                .unwrap()
                .delivered()["outcome"]
                .as_str(),
            Some("context_overflow")
        );
    }
}
