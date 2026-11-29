//! Drives one Agent invocation. The prepared graph is shared; transcript, retry and
//! pending summary are invocation-local, including in standalone runners.

mod compaction;

use self::compaction::Compaction;
use crate::{ChatError, error::InvalidSnafu};
use mf_runtime::{
    EmissionSink, ExecutionContext, ExecutionScope, Inputs, NodeBuildError, NodeConfig,
    NodeExecutionError, NodeMetadata, NodePortContract, NodePorts, NodeRegistration, NodeResult,
    NodeValue, PortSpec, PreparedNode, PreparedSubgraph, SubgraphNode, SubgraphStream, ValueRef,
    ValueType, decode_input,
};
use mf_telemetry::{
    Count,
    event::{LoopStopReason, LoopSummary},
};
use snafu::{OptionExt, ResultExt, ensure};
use std::collections::BTreeMap;

#[derive(NodeConfig)]
struct Config {
    body: PreparedSubgraph,
    budget: PreparedSubgraph,
    summary: PreparedSubgraph,
}

struct AgentLoop {
    id: String,
    config: Config,
}

inventory::submit! {
    NodeRegistration {
        kind: "chat.agent_loop",
        factory: mf_runtime::NodeFactory::Subgraph {
            scope: Some(mf_runtime::SubgraphScope::Loop),
            flow_parameters: Config::flow_parameters,
            plain: |_| mf_runtime::NodeInvalidSubgraphSnafu {
                message: "Agent Loop requires a round, budget and summary Flow",
            }.fail(),
            prepared: prepare,
        },
    }
}

fn prepare(
    id: &str,
    config: serde_json::Value,
    bodies: BTreeMap<String, PreparedSubgraph>,
) -> Result<PreparedNode, NodeBuildError> {
    let config = Config::from_config(config, bodies)?;
    ensure!(
        config
            .body
            .relations
            .as_ref()
            .and_then(|r| r.scope.as_ref())
            .is_some_and(|scope| {
                scope.values == frame_ports()
                    && scope.state_outputs == [("messages".into(), "messages".into())].into()
                    && scope.writes.is_empty()
                    && scope.exits.is_empty()
            }),
        mf_runtime::NodeInvalidSubgraphSnafu {
            message: "Agent Loop body requires the Agent round frame"
        }
    );
    ensure!(
        !config.body.is_event_stream()
            && [&config.budget, &config.summary].iter().all(|body| {
                !body.is_event_stream()
                    && body.stream_outputs.is_empty()
                    && body.inputs.stdin.is_empty()
            }),
        mf_runtime::NodeInvalidSubgraphSnafu {
            message: "Agent rounds must finish; budget and summary Flows must be terminal-only"
        }
    );
    PreparedNode::subgraph(
        AgentLoop {
            id: id.into(),
            config,
        },
        NodeMetadata::default(),
    )
}

fn records() -> ValueType {
    ValueType::List(Box::new(ValueType::Object))
}

fn frame_ports() -> BTreeMap<String, ValueType> {
    [
        ("messages".into(), records()),
        ("tools".into(), ValueType::Map(Box::new(ValueType::Flow))),
        (
            "tool_properties".into(),
            ValueType::Map(Box::new(ValueType::Object)),
        ),
        ("tool_definitions".into(), records()),
        ("model".into(), ValueType::String),
        ("base_url".into(), ValueType::String),
        ("api_key".into(), ValueType::String),
    ]
    .into()
}

impl NodePortContract for AgentLoop {
    fn ports(&self) -> NodePorts {
        let mut inputs: Vec<_> = frame_ports()
            .into_iter()
            .map(|(k, t)| PortSpec::owned(k, t, true))
            .collect();
        inputs.push(PortSpec::new("context", ValueType::Object, true));
        NodePorts {
            inputs,
            outputs: vec![
                PortSpec::new("messages", records(), true),
                PortSpec::new("usages", records(), true),
                PortSpec::new("status", ValueType::String, true),
                PortSpec::new("text", ValueType::String, true),
                PortSpec::new("error", ValueType::String, true),
                PortSpec::new("append", ValueType::Object, false),
                PortSpec::new("replace_context", ValueType::Object, false),
            ],
        }
    }
}

#[derive(NodeValue)]
struct Round {
    messages: Vec<ValueRef>,
    usages: Vec<ValueRef>,
    outcome: String,
    text: ValueRef,
    error: Option<ValueRef>,
}

impl SubgraphNode for AgentLoop {
    fn body(&self) -> &PreparedSubgraph {
        &self.config.body
    }

    fn supports_success_dependencies(&self) -> bool {
        false
    }

    fn execute(
        &self,
        inputs: Inputs,
        ctx: &mut ExecutionContext,
        sink: &mut dyn EmissionSink,
    ) -> Result<NodeResult, NodeExecutionError> {
        Ok(self.run(inputs, ctx, sink)?)
    }
}

impl AgentLoop {
    fn run(
        &self,
        mut frame: Inputs,
        ctx: &mut ExecutionContext,
        sink: &mut dyn EmissionSink,
    ) -> Result<NodeResult, ChatError> {
        let policy = decode_input(&mut frame, "context")?;
        let mut transcript = Transcript {
            prefix: decode_input(&mut frame, "messages")?,
            covered: None,
            generated: Vec::new(),
            usages: Vec::new(),
        };
        let mut compaction = Compaction::from_context(self, policy, &frame)?;
        let body = &self.config.body;
        let mut stream = SubgraphStream::new(self.id.as_str(), ctx, sink);
        let mut passes = 0;
        let mut retry = None;
        let terminal = loop {
            ctx.check_future_limits(None)
                .map_err(NodeExecutionError::from)?;
            let retried = retry.is_some();
            let request = match (retry.take(), &mut compaction) {
                (Some(request), _) => request,
                (None, Some(compaction)) => compaction.project(&mut transcript, ctx)?,
                (None, None) => transcript.request()?,
            };
            frame.insert("messages".into(), request.clone());
            let scope = ExecutionScope::new(
                body.scope_key(&self.id, "body"),
                body.scope_input()
                    .map_or(mf_runtime::LOOP_SOURCE_ID, |s| s.as_str()),
                passes,
                frame.clone(),
                BTreeMap::new(),
            )?;
            let (outputs, _, _) =
                ctx.run_loop_pass(scope, |child| body.execute_with_sink(child, &mut stream))?;
            passes += 1;
            let mut round = Round::from_values(outputs)?;
            transcript.usages.append(&mut round.usages);
            if round.outcome == "context_overflow"
                && !retried
                && let Some(compaction) = &mut compaction
            {
                retry = compaction.recover(&mut transcript, &request, ctx)?;
                if retry.is_some() {
                    continue;
                }
            }
            transcript.generated.append(&mut round.messages);
            if round.outcome != "continue" {
                break round;
            }
        };
        let succeeded = terminal.outcome == "completed";
        if let Some(compaction) = compaction {
            compaction.finish(&mut transcript, succeeded, ctx)?;
        }
        transcript.result(
            terminal,
            succeeded,
            Count::try_from(passes as i64)
                .boxed()
                .context(mf_runtime::NodePluginFailedSnafu)?,
        )
    }
}

struct Transcript {
    // A checkpoint replaces the input prefix and exactly this many append-only additions.
    prefix: ValueRef,
    covered: Option<usize>,
    generated: Vec<ValueRef>,
    usages: Vec<ValueRef>,
}

// CEL-derived tool batches can be secret as a whole. Preserve that sensitivity when joining lists.
fn message_list(messages: impl IntoIterator<Item = ValueRef>) -> ValueRef {
    let messages = ValueRef::array(messages);
    if messages.contains_secret() {
        messages.into_secret()
    } else {
        messages
    }
}

impl Transcript {
    fn request(&self) -> Result<ValueRef, ChatError> {
        let tail = self.generated.iter().skip(self.covered.unwrap_or(0));
        if tail.len() == 0 {
            return Ok(self.prefix.clone());
        }
        let prefix = self.prefix.as_array().context(InvalidSnafu {
            field: "Agent messages",
            reason: "expected a list",
        })?;
        Ok(message_list(prefix.iter().chain(tail).cloned()))
    }

    fn result(
        self,
        terminal: Round,
        succeeded: bool,
        passes: Count,
    ) -> Result<NodeResult, ChatError> {
        let context = (succeeded && self.covered.is_some())
            .then(|| self.request())
            .transpose()?;
        let status = ValueRef::from(if succeeded { "succeeded" } else { "failed" });
        let error = terminal
            .error
            .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            .unwrap_or_else(|| {
                if succeeded {
                    "".into()
                } else {
                    format!("Agent stopped with outcome `{}`.", terminal.outcome).into()
                }
            });
        let messages = message_list(self.generated);
        let usages = ValueRef::array(self.usages);
        let mut result = vec![
            ("status".into(), status.clone()),
            ("usages".into(), usages.clone()),
            ("error".into(), error.clone()),
        ];
        let (selected, skipped) = if let Some(context) = context {
            result.extend([
                ("display_messages".into(), messages.clone()),
                ("context_messages".into(), context),
            ]);
            ("replace_context", "append")
        } else {
            result.push(("messages".into(), messages.clone()));
            ("append", "replace_context")
        };
        Ok(NodeResult {
            outputs: [
                (selected.into(), ValueRef::object(result)),
                ("messages".into(), messages),
                ("usages".into(), usages),
                ("status".into(), status),
                ("text".into(), terminal.text),
                ("error".into(), error),
            ]
            .into(),
            skipped: [skipped.into()].into(),
            loop_summary: Some(LoopSummary {
                pass_count: passes,
                reason: LoopStopReason::Condition,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{GraphRelations, ScopeRelations};
    use serde_json::json;

    fn unused() -> PreparedSubgraph {
        PreparedSubgraph::new(vec![], vec![], |_| panic!("unexpected auxiliary call"))
    }

    fn round() -> PreparedSubgraph {
        unused().with_relations(GraphRelations {
            scope: Some(ScopeRelations {
                input: mf_runtime::LOOP_SOURCE_ID.into(),
                values: frame_ports(),
                state_outputs: [("messages".into(), "messages".into())].into(),
                writes: Default::default(),
                exits: Default::default(),
            }),
            ..Default::default()
        })
    }

    #[test]
    fn requires_a_round_frame_and_terminal_auxiliary_flows_before_execution() {
        let registry = mf_runtime::NodeRegistry::from_inventory().unwrap();
        let registration = registry.get("chat.agent_loop").unwrap();
        let plain = registration.instantiate(json!({})).err().unwrap();
        assert!(plain.to_string().contains("requires a round"));
        let build = |body, summary| {
            prepare(
                "repeat",
                json!({"body":{},"budget":{},"summary":{}}),
                [
                    ("body".into(), body),
                    ("budget".into(), unused()),
                    ("summary".into(), summary),
                ]
                .into(),
            )
        };
        let unscoped = build(unused(), unused()).err().unwrap();
        assert!(unscoped.to_string().contains("round frame"));
        let streaming = PreparedSubgraph::streaming(
            vec![],
            vec![],
            vec![PortSpec::new("delta", ValueType::String, false)],
            |_, _| panic!("unexpected summary"),
        );
        assert!(
            build(round(), streaming)
                .err()
                .unwrap()
                .to_string()
                .contains("terminal-only")
        );
        assert!(
            !build(round(), unused())
                .unwrap()
                .execution
                .as_task_node()
                .unwrap()
                .supports_success_dependencies()
        );
    }

    #[test]
    fn failed_round_without_provider_detail_returns_an_append_with_an_error() {
        let round = Round {
            messages: vec![],
            usages: vec![],
            outcome: "failed".into(),
            text: "".into(),
            error: None,
        };
        let result = Transcript {
            prefix: json!([]).into(),
            covered: None,
            generated: vec![],
            usages: vec![],
        }
        .result(round, false, Count::ZERO)
        .unwrap();
        assert_eq!(result.outputs["status"], ValueRef::from("failed"));
        assert!(
            result.outputs["error"]
                .as_str()
                .unwrap()
                .contains("outcome `failed`")
        );
        let append = result.outputs["append"].as_object().unwrap();
        assert_eq!(append["status"], result.outputs["status"]);
        assert_eq!(append["error"], result.outputs["error"]);
        assert_eq!(append["messages"], ValueRef::array([]));
        assert_eq!(append["usages"], ValueRef::array([]));
        assert_eq!(result.skipped, ["replace_context".into()].into());
        let summary = result.loop_summary.unwrap();
        assert_eq!(summary.pass_count, Count::ZERO);
        assert_eq!(summary.reason, LoopStopReason::Condition);
    }

    #[test]
    fn standalone_policy_is_optional_but_rejects_malformed_budgets_before_any_provider_call() {
        let owner = AgentLoop {
            id: "repeat".into(),
            config: Config {
                body: round(),
                budget: unused(),
                summary: unused(),
            },
        };
        let parse = |policy| {
            Compaction::from_context(&owner, json!({"compaction":policy}).into(), &Inputs::new())
        };
        let mut policy = crate::CompactionContext::default();
        let mut value = serde_json::to_value(&policy).unwrap();
        value["reserve_tokens"] = json!("none");
        assert!(matches!(parse(value), Err(ChatError::AgentPolicy { .. })));
        policy.enabled = false;
        assert!(parse(json!(policy)).unwrap().is_none());
        policy.enabled = true;
        policy.background_tokens = -1;
        assert!(matches!(
            parse(json!(policy)),
            Err(ChatError::Invalid {
                field: "Agent compaction",
                ..
            })
        ));
    }
}
