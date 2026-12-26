//! Persistent chat operations shared by direct APIs and the application Flow.

mod call_events;
mod confirmation;
mod context;
pub mod contract;
pub mod display;
mod error;
pub mod flows;
mod host;
mod input_queue;
mod model_selection;
mod models;
pub mod nodes;
pub mod performance;
mod preview;
mod schema;
mod session;
mod steering;
mod storage;
pub mod subagent;
mod subagent_observer;
mod title;
mod tool_metrics;
mod turn;
mod usage;
pub use call_events::{CallEventCollector, CallEventError, CompactionActivity};
pub mod workflow;

pub use confirmation::{ToolConfirmationDecision, ToolConfirmationInbox, ToolConfirmationRequest};
pub use context::{ModelContext, context_tokens};
pub use contract::{
    CallUsage, CompactionConfig, CompactionContext, Completion, ConversationContext,
    ConversationInputs, ConversationResult, DEFAULT_COMPACTION_CONTEXT_WINDOW, MessageUpdate,
    ModelContextRevision, ResultAlternatives, TitleContext, UncommittedCompletion,
};
pub use error::{BackendSnafu, CaptureSnafu, ChatError};
pub use host::{ChatHost, ChatJob, HostConfig, PromptSubmission, QueuedTurn};
pub use input_queue::{ClaimedTurn, NextTurnQueue, PendingMessageId};
pub use model_selection::{ModelSelection, ModelSelectionCancellation, ModelSelectionUpdate};
pub use models::{Message, ModelCall, Session, Turn};
pub use preview::{
    PreviewConsumer, PreviewDelta, PreviewEvent, PreviewFragment, PreviewPart, PreviewReceiver,
    ToolOutputContext, ToolOutputUpdate,
};
pub use session::{MessagePage, MessageRecord, SessionPage};
pub use steering::SteeringInbox;
pub use storage::ChatDatabase;
pub use subagent::{
    AgentCallFrame, AgentRunDraft, AgentRunPage, AgentRunRecord, AgentRunSummary, SubAgentEvent,
    SubAgentEventEnvelope, SubAgentMessageCommitted, SubAgentRunFinished, SubAgentRunStarted,
    SubAgentTurnSummary, SubAgentUsageRecorded,
};
pub use subagent_observer::SubAgentObserver;
pub use tool_metrics::{ToolExecution, ToolExecutionMetrics, ToolExecutionPhase};
pub use turn::{Invocation, ModelIdentity};
pub use usage::CallPurpose;
pub use usage::{
    CallTiming, CallTokenRates, LatencySummary, PerformanceSummary, TokenCounter, TokenRateSummary,
    UsageGroup, UsageGrouping, UsageQuery, UsageStatistics, UsageSummary,
};

pub use mfn_llm::{
    ChatMessage, MessageMetadata, ModelInfo, TextDelta, ToolCallDelta, UsageAttribution, UsageNode,
    UsageScope,
};

pub use workflow::{ConversationBackend, ModelContextWindowCache, WorkflowProfile};
