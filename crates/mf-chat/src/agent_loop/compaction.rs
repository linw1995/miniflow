use super::{AgentLoop, Transcript};
use crate::{
    ChatError, CompactionContext,
    error::{AgentPolicySnafu, InvalidSnafu},
};
use mf_runtime::{
    DiscardSink, ExecutionContext, FlowInvocation, Inputs, NodeValue, ValueRef, WorkflowArguments,
    decode_input, decode_node_value,
};
use snafu::{OptionExt, ResultExt, ensure};
use std::sync::Arc;

#[derive(NodeValue)]
struct Budget {
    state: ValueRef,
    tokens_before: i64,
}

struct Pending {
    covered: usize,
    job: FlowInvocation,
}

pub struct Compaction<'a> {
    owner: &'a AgentLoop,
    parameters: WorkflowArguments,
    hard_limit: i64,
    soft_limit: i64,
    pending: Option<Pending>,
    declined_at: Option<usize>,
    usages: Vec<ValueRef>,
}

impl<'a> Compaction<'a> {
    pub fn from_context(
        owner: &'a AgentLoop,
        context: ValueRef,
        frame: &Inputs,
    ) -> Result<Option<Self>, ChatError> {
        let Some(policy) = context.get("compaction") else {
            return Ok(None);
        };
        let policy: CompactionContext =
            decode_node_value(policy.clone()).context(AgentPolicySnafu)?;
        if !policy.enabled {
            return Ok(None);
        }
        ensure!(
            policy.context_window >= 0
                && policy.reserve_tokens >= 0
                && policy.background_tokens >= 0
                && policy.keep_recent_tokens >= 0,
            InvalidSnafu {
                field: "Agent compaction",
                reason: "token budgets must be non-negative"
            }
        );
        let mut args = Inputs::new();
        for name in ["model", "base_url", "api_key"] {
            args.insert(
                format!("params.{name}"),
                frame
                    .get(name)
                    .context(InvalidSnafu {
                        field: "Agent compaction",
                        reason: "missing provider input",
                    })?
                    .clone(),
            );
        }
        args.insert(
            "params.keep_recent_tokens".into(),
            policy.keep_recent_tokens.into(),
        );
        args.insert(
            "params.custom_instructions".into(),
            policy.custom_instructions.into(),
        );
        let hard_limit = policy.context_window - policy.reserve_tokens;
        Ok(Some(Self {
            owner,
            parameters: WorkflowArguments(args),
            hard_limit,
            soft_limit: hard_limit.saturating_sub(policy.background_tokens),
            pending: None,
            declined_at: None,
            usages: Vec::new(),
        }))
    }

    fn measure(
        &self,
        ctx: &mut ExecutionContext,
        messages: &ValueRef,
        usage: Option<&ValueRef>,
    ) -> Result<Budget, ChatError> {
        let body = &self.owner.config.budget;
        let args = WorkflowArguments(
            [
                ("params.messages".into(), messages.clone()),
                ("params.usages".into(), ValueRef::array(usage.cloned())),
            ]
            .into(),
        );
        let outputs = ctx.run_call(
            &body.scope_key(&self.owner.id, "budget"),
            args,
            &body.nodes,
            |child| body.invoke_with_sink(child, &mut DiscardSink),
        )?;
        Ok(Budget::from_values(outputs)?)
    }

    fn start(
        &mut self,
        ctx: &ExecutionContext,
        covered: usize,
        messages: ValueRef,
        budget: Budget,
    ) -> Result<(), ChatError> {
        let body = self.owner.config.summary.clone();
        let key = body.scope_key(&self.owner.id, "summary");
        let mut args = self.parameters.clone();
        args.0.extend([
            ("params.messages".into(), messages),
            ("params.state".into(), budget.state),
            ("params.tokens_before".into(), budget.tokens_before.into()),
        ]);
        let child = ctx.fork_domain_with_observation(ctx.observation().cloned());
        let job = FlowInvocation::start_body(
            Arc::new(move |ctx, sink| {
                ctx.run_call(&key, args.clone(), &body.nodes, |child| {
                    body.invoke_with_sink(child, sink)
                })
            }),
            child,
        )?;
        self.pending = Some(Pending { covered, job });
        Ok(())
    }

    fn ready(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.job.is_finished())
    }

    fn collect(&mut self, transcript: &mut Transcript) -> Result<bool, ChatError> {
        let Some(Pending { covered, job }) = self.pending.take() else {
            return Ok(false);
        };
        let mut outputs = job.join()?.context(InvalidSnafu {
            field: "Agent compaction",
            reason: "summary must be a finite Flow",
        })?;
        self.usages
            .extend(decode_input::<Vec<ValueRef>>(&mut outputs, "usages")?);
        if !decode_input::<bool>(&mut outputs, "compacted")? {
            // A failed/skipped hard-boundary attempt cannot prepare a retry for the same request.
            self.declined_at = Some(covered);
            return Ok(false);
        }
        transcript.prefix = decode_input(&mut outputs, "messages")?;
        transcript.covered = Some(covered);
        self.declined_at = None;
        Ok(true)
    }

    pub fn project(
        &mut self,
        transcript: &mut Transcript,
        ctx: &mut ExecutionContext,
    ) -> Result<ValueRef, ChatError> {
        let installed = self.ready() && self.collect(transcript)?;
        let mut request = transcript.request()?;
        // Counters for the old projection do not describe the new checkpoint.
        let usage = if installed {
            None
        } else {
            transcript.usages.last()
        };
        let mut budget = self.measure(ctx, &request, usage)?;
        if budget.tokens_before > self.hard_limit
            && self.pending.is_some()
            && self.collect(transcript)?
        {
            request = transcript.request()?;
            budget = self.measure(ctx, &request, None)?;
        }
        let covered = transcript.generated.len();
        if self.pending.is_none()
            && self.declined_at != Some(covered)
            && budget.tokens_before > self.soft_limit
        {
            let must_wait = budget.tokens_before > self.hard_limit;
            self.start(ctx, covered, request.clone(), budget)?;
            if must_wait && self.collect(transcript)? {
                request = transcript.request()?;
            }
        }
        Ok(request)
    }

    pub fn recover(
        &mut self,
        transcript: &mut Transcript,
        rejected: &ValueRef,
        ctx: &mut ExecutionContext,
    ) -> Result<Option<ValueRef>, ChatError> {
        let covered = transcript.generated.len();
        if let Some(pending) = &self.pending {
            let current = pending.covered == covered;
            if self.collect(transcript)? {
                let request = transcript.request()?;
                if &request != rejected {
                    return Ok(Some(request));
                }
            }
            if current {
                return Ok(None);
            }
        }
        if self.declined_at == Some(covered) {
            return Ok(None);
        }
        let budget = self.measure(ctx, rejected, None)?;
        self.start(ctx, covered, rejected.clone(), budget)?;
        if !self.collect(transcript)? {
            return Ok(None);
        }
        let request = transcript.request()?;
        Ok((request != *rejected).then_some(request))
    }

    pub fn finish(
        mut self,
        transcript: &mut Transcript,
        succeeded: bool,
        ctx: &mut ExecutionContext,
    ) -> Result<(), ChatError> {
        if succeeded || self.ready() {
            self.collect(transcript)?;
        }
        // The final answer can cross the hard limit even when the input fitted. Do not
        // summarize again if this invocation already has a checkpoint or a failed model call.
        if succeeded && transcript.covered.is_none() && self.usages.is_empty() {
            let request = transcript.request()?;
            let budget = self.measure(ctx, &request, transcript.usages.last())?;
            if budget.tokens_before > self.hard_limit {
                self.start(ctx, transcript.generated.len(), request, budget)?;
                self.collect(transcript)?;
            }
        }
        transcript.usages.append(&mut self.usages);
        Ok(())
    }
}
