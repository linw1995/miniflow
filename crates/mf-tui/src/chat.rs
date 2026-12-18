//! A single conversation execution lane over a supplied workflow executable.

use crate::{
    run::{LocalObservation, RunError, RunOptions},
    runner::{PreparedRunner, RunnerCompletion, RunnerError, RunnerInvocation},
};
use mf_chat::contract::{ChatContract, CompletionState, ReconciledCompletion, TurnExit};
use mf_chat::{
    ChatDatabase, ConversationResult, Invocation, ModelInfo, ModelSelection,
    ModelSelectionCancellation, NextTurnQueue, PendingMessageId, Session, SessionPage,
    UncommittedCompletion, display,
};
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::{
    io,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

mod clipboard;
mod history;
mod preview;
use preview::Capture;
pub use preview::{LivePreview, LiveSubAgentRun, PreviewError};
mod remote_backend;
pub use remote_backend::RemoteChatController;
mod transcript;
mod ui;
pub use ui::{run_chat, run_remote_chat};
const QUEUE_CAPACITY: usize = 16;
const PAGE_SIZE: usize = 50;

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum ChatRunError {
    #[snafu(transparent)]
    Domain { source: mf_chat::ChatError },
    #[snafu(transparent)]
    Inputs {
        source: mf_runtime::WorkflowInputError,
    },
    #[snafu(transparent)]
    Observation { source: RunError },
    #[snafu(transparent)]
    Runner { source: RunnerError },
    #[snafu(display("could not {operation}: {source}"))]
    Io {
        operation: &'static str,
        source: io::Error,
    },
    #[snafu(display("chat requires terminal stdin and stderr"))]
    TerminalRequired,
    #[snafu(display("turn cancelled before launch"))]
    Cancelled,
    #[snafu(display("chat command queue is full"))]
    QueueFull,
    #[snafu(display("chat controller is closed"))]
    Closed,
    #[snafu(display("chat controller worker panicked"))]
    WorkerPanic,
    #[snafu(display("finish, cancel, or recover the current turn first"))]
    Busy,
    #[snafu(display("this session is not accepting next-turn input"))]
    NextTurnClosed,
    #[snafu(display("this turn is not accepting steering input"))]
    SteeringClosed,
    #[snafu(display("there is no reply to recover"))]
    MissingReply,
    #[snafu(display("invalid chat options: {reason}"))]
    Options { reason: &'static str },
    #[snafu(display("remote chat error: {message}"))]
    Remote { message: String },
}

#[derive(Clone, Debug)]
pub struct ChatOptions {
    pub database_path: PathBuf,
    pub profile: String,
    pub run: RunOptions,
}

pub struct ChatLaunch {
    pub executable: PathBuf,
    pub runner: PreparedRunner,
    pub contract: ChatContract,
    pub options: ChatOptions,
    pub parameters: mf_runtime::WorkflowArguments,
}
impl ChatLaunch {
    pub fn prepare(executable: &Path, options: ChatOptions) -> Result<Self, ChatRunError> {
        ensure!(
            !options.profile.trim().is_empty(),
            OptionsSnafu {
                reason: "requires a nonblank profile"
            }
        );
        let runner =
            PreparedRunner::load(executable, mf_chat::contract::MAX_RECOVERY_BYTES as u64)?;
        let contract = ChatContract::from_manifest(runner.manifest())?;
        let parameters = options
            .run
            .parsed_workflow_arguments(&contract.parameters)?;
        ModelSelection::prepare(
            &options.database_path,
            &options.profile,
            &contract,
            &parameters,
        )?;
        Ok(Self {
            executable: executable.to_path_buf(),
            runner,
            contract,
            options,
            parameters,
        })
    }

    pub fn reload_with_selection(
        &self,
        current: &ModelSelection,
    ) -> Result<(Self, ModelSelection), ChatRunError> {
        let runner = PreparedRunner::load(
            &self.executable,
            mf_chat::contract::MAX_RECOVERY_BYTES as u64,
        )?;
        let contract = ChatContract::from_manifest(runner.manifest())?;
        let parameters = self
            .options
            .run
            .parsed_workflow_arguments(&contract.parameters)?;
        let selection = current.reload(&contract, &parameters)?;
        Ok((
            Self {
                executable: self.executable.clone(),
                runner,
                contract,
                options: self.options.clone(),
                parameters,
            },
            selection,
        ))
    }

    pub fn open_database(&self) -> Result<(ChatDatabase, ModelSelection), ChatRunError> {
        let database = ChatDatabase::open(&self.options.database_path)?;
        let mut selection = ModelSelection::prepare(
            database.path(),
            &self.options.profile,
            &self.contract,
            &self.parameters,
        )?;
        selection.commit_startup_preferences()?;
        Ok((database, selection))
    }

    /// Open a session host over the same prepared executable without a terminal controller.
    pub fn open_host(self) -> Result<mf_chat::ChatHost, ChatRunError> {
        let (database, mut selection) = self.open_database()?;
        // The browser has no model picker, so fill an unset default the way the terminal does.
        if selection.needs_default_model() {
            selection.discover_default_model();
        }
        let parameters = mf_runtime::resolve_workflow_inputs(
            &self.contract.parameters,
            selection.effective_parameters(),
            |name| std::env::var_os(name),
        )?;
        let profile = mf_chat::WorkflowProfile::with_backend(
            self.options.profile.clone(),
            Arc::new(ExternalBackend {
                launch: Arc::new(self),
                parameters,
                terminal: None,
            }),
        )?;
        Ok(mf_chat::ChatHost::from_database(
            database,
            mf_chat::HostConfig::new(profile),
        )?)
    }
}

pub enum ChatCommand {
    ListSessions {
        after: Option<String>,
    },
    Load {
        session_id: String,
        before: Option<i64>,
    },
    ListModels,
    SelectModel {
        model: String,
    },
    Submit {
        session_id: Option<String>,
        prompt: String,
    },
    Retry {
        turn_id: String,
    },
    Save,
    Abandon,
    Reload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadDisposition {
    Started,
    Queued(Option<PendingMessageId>),
}

#[derive(Clone, Debug)]
enum QueuedItem {
    Prompt(Arc<str>),
    Reload,
}

enum QueueStep {
    Reload,
    Prompt(mf_chat::ClaimedTurn<QueuedItem>),
    Stop(Vec<String>),
}

impl QueuedItem {
    fn display_text(&self) -> Arc<str> {
        match self {
            Self::Prompt(text) => Arc::clone(text),
            Self::Reload => Arc::from("/reload"),
        }
    }
}

impl AsRef<str> for QueuedItem {
    fn as_ref(&self) -> &str {
        match self {
            Self::Prompt(text) => text,
            Self::Reload => "/reload",
        }
    }
}

fn queued_prompts(items: Vec<QueuedItem>) -> Vec<String> {
    items
        .into_iter()
        .filter_map(|item| match item {
            QueuedItem::Prompt(text) => Some(text.to_string()),
            QueuedItem::Reload => None,
        })
        .collect()
}

pub enum ChatEvent {
    Sessions(SessionPage),
    Loaded {
        session: Session,
        page: display::Page,
        context_tokens: Option<u64>,
    },
    Models(Result<Vec<ModelInfo>, String>),
    ModelSelected {
        model: Option<String>,
        context_window: Option<u64>,
        automatic: bool,
        warning: Option<String>,
    },
    ContextWindow {
        model: String,
        context_window: Option<u64>,
    },
    Submitted {
        session: Session,
        invocation: Invocation,
        prompt: String,
    },
    /// A committed predecessor released this entry. `Submitted` still requires durable admission.
    NextTurnClaimed {
        id: PendingMessageId,
        invocation: Invocation,
    },
    /// Remote server advanced a queued follow-up turn.
    RemoteTurnClaimed {
        invocation: Invocation,
    },
    /// Remote server completed or reconciled a turn.
    RemoteFinished {
        invocation: Invocation,
        phase: mf_protocol::chat::SessionPhase,
        detail: Option<String>,
        notice: Option<String>,
        diagnostics: Vec<String>,
        result: Option<mf_chat::ConversationResult>,
        saved: bool,
        retained: bool,
        stderr: String,
        capture_error: Option<String>,
    },
    /// Remote WebSocket connection state transition.
    Connection(crate::remote::ConnectionState),
    UnsentNextTurns {
        session_id: String,
        prompts: Vec<String>,
    },
    UnsentSteering {
        invocation: Invocation,
        prompts: Vec<String>,
    },
    Observing(LocalObservation),
    Preview {
        invocation: Invocation,
        preview: LivePreview,
    },
    Compacting {
        invocation: Invocation,
        active: bool,
    },
    Finished {
        invocation: Invocation,
        resolution: Result<ReconciledCompletion, mf_chat::ChatError>,
        status: Option<ExitStatus>,
        stderr: String,
        capture_error: Option<String>,
    },
    Error {
        admission: bool,
        source: ChatRunError,
    },
    Reloaded {
        description: Box<mf_telemetry::description::WorkflowDescription>,
        supports_steering: bool,
        supports_model_selection: bool,
        model: Option<String>,
        context_window: Option<u64>,
        loading_default_model: bool,
        workflow_name: String,
        warning: Option<String>,
    },
}

type ActiveCompaction = Arc<Mutex<Option<(Invocation, mf_chat::CompactionActivity)>>>;
type ActiveSteering = Arc<Mutex<Option<mf_chat::SteeringInbox>>>;
type ActiveNextTurns = Arc<Mutex<Option<NextTurnQueue<QueuedItem>>>>;

pub struct ChatController {
    inner: ChatControllerInner,
}

enum ChatControllerInner {
    Local(Box<LocalChatController>),
    Remote(Box<RemoteChatController>),
}

struct LocalChatController {
    next_turns: ActiveNextTurns,
    steering: ActiveSteering,
    supports_steering: Arc<AtomicBool>,
    _database: Arc<ChatDatabase>,
    commands: SyncSender<ChatCommand>,
    events: Receiver<ChatEvent>,
    deferred: Mutex<Option<ChatEvent>>,
    preview: Arc<Mutex<Capture>>,
    preview_revision: AtomicU64,
    compacting: ActiveCompaction,
    presented_compacting: AtomicBool,
    presented_invocation: Mutex<Option<Invocation>>,
    supports_model_selection: Arc<AtomicBool>,
    initial_model: Option<String>,
    loading_default_model: bool,
    model_selection_cancel: ModelSelectionCancellation,
    closed: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(), ChatRunError>>>,
}

impl ChatController {
    pub fn connect(
        config: crate::remote::RemoteConfig,
        server: &mf_protocol::ServerInfo,
        mode: crate::remote::AttachMode,
        initial_session: Option<String>,
    ) -> Result<Self, ChatRunError> {
        let remote = RemoteChatController::connect(config, server, mode, initial_session)?;
        Ok(Self {
            inner: ChatControllerInner::Remote(Box::new(remote)),
        })
    }

    pub fn open(launch: ChatLaunch) -> Result<Self, ChatRunError> {
        Ok(Self {
            inner: ChatControllerInner::Local(Box::new(LocalChatController::open(launch)?)),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_db(&self) -> &Arc<ChatDatabase> {
        match &self.inner {
            ChatControllerInner::Local(local) => &local._database,
            ChatControllerInner::Remote(_) => {
                panic!("test_db is only available on local test controller")
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn test_preview(&self) -> &Arc<Mutex<Capture>> {
        match &self.inner {
            ChatControllerInner::Local(local) => &local.preview,
            ChatControllerInner::Remote(_) => {
                panic!("test_preview is only available on local test controller")
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_next(&self, session_id: &str) -> Vec<(PendingMessageId, Arc<str>)> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.pending_next(session_id),
            ChatControllerInner::Remote(_) => Vec::new(),
        }
    }

    pub fn is_remote_attach(&self) -> bool {
        matches!(
            &self.inner,
            ChatControllerInner::Remote(r) if r.attach_mode() == crate::remote::AttachMode::RemoteAttach
        )
    }

    pub fn remote_badge(&self) -> Option<(String, crate::remote::ConnectionState)> {
        match &self.inner {
            ChatControllerInner::Remote(r)
                if r.attach_mode() == crate::remote::AttachMode::RemoteAttach =>
            {
                Some((r.endpoint_label().to_owned(), r.connection_state()))
            }
            _ => None,
        }
    }

    pub fn initial_context_window(&self) -> Option<u64> {
        match &self.inner {
            ChatControllerInner::Local(_) => None,
            ChatControllerInner::Remote(r) => r.initial_context_window(),
        }
    }

    pub fn request_history(
        &self,
        history: &mut history::History,
        session_id: &str,
        range: std::ops::Range<i64>,
    ) -> Result<(), ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => {
                history.request(&local._database, session_id, range)
            }
            ChatControllerInner::Remote(remote) => {
                let fetch = remote.history_fetcher(session_id, range.clone());
                history.request_with(range, fetch)
            }
        }
    }

    pub fn request_subagent(
        &self,
        cache: &mut history::SubAgentCache,
        run_id: &str,
    ) -> Result<(), ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => cache.request(&local._database, run_id),
            ChatControllerInner::Remote(remote) => {
                let fetch = remote.subagent_fetcher(run_id);
                cache.request_with(run_id, fetch)
            }
        }
    }

    pub fn display_reply(
        &self,
        invocation: &Invocation,
        expected_messages: usize,
    ) -> Option<Result<Vec<display::Message>, mf_chat::ChatError>> {
        match &self.inner {
            ChatControllerInner::Local(local) => {
                Some(local._database.display_reply(invocation, expected_messages))
            }
            ChatControllerInner::Remote(_) => None,
        }
    }

    pub fn queue_next(
        &self,
        session_id: &str,
        text: String,
    ) -> Result<PendingMessageId, ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.queue_next(session_id, text),
            ChatControllerInner::Remote(remote) => {
                remote.queue_next(session_id, text)?;
                // Remote queue IDs are tracked on the server; UI ignores the returned ID.
                Ok(NextTurnQueue::<String>::new(Invocation::new(session_id))
                    .enqueue("x".into())
                    .expect("placeholder id"))
            }
        }
    }

    pub fn reload(&self) -> Result<ReloadDisposition, ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.reload(),
            ChatControllerInner::Remote(remote) => remote.reload(),
        }
    }

    pub fn pending_next_texts(&self, session_id: &str) -> Vec<Arc<str>> {
        match &self.inner {
            ChatControllerInner::Local(local) => local
                .pending_next(session_id)
                .into_iter()
                .map(|(_, text)| text)
                .collect(),
            ChatControllerInner::Remote(remote) => remote
                .pending_next_entries(session_id)
                .into_iter()
                .map(|(_, text)| text)
                .collect(),
        }
    }

    pub fn pending_steering_texts(&self, target: &Invocation) -> Vec<Arc<str>> {
        match &self.inner {
            ChatControllerInner::Local(local) => {
                local.steering(target).map_or_else(Vec::new, |inbox| {
                    inbox.pending().into_iter().map(|(_, text)| text).collect()
                })
            }
            ChatControllerInner::Remote(remote) => remote
                .pending_steering_entries(target)
                .into_iter()
                .map(|(_, text)| text)
                .collect(),
        }
    }

    pub fn withdraw_next(&self, session_id: &str, id: PendingMessageId) -> Option<String> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.withdraw_next(session_id, id),
            ChatControllerInner::Remote(remote) => remote.withdraw_last_next(session_id),
        }
    }

    pub fn withdraw_last_next(&self, session_id: &str) -> Option<String> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.withdraw_last_next(session_id),
            ChatControllerInner::Remote(remote) => remote.withdraw_last_next(session_id),
        }
    }

    pub fn withdraw_last_steering(&self, target: &Invocation) -> Option<String> {
        match &self.inner {
            ChatControllerInner::Local(local) => local
                .steering(target)
                .and_then(|inbox| inbox.withdraw_last()),
            ChatControllerInner::Remote(remote) => remote.withdraw_last_steering(target),
        }
    }

    pub fn supports_steering(&self) -> bool {
        match &self.inner {
            ChatControllerInner::Local(local) => local.supports_steering(),
            ChatControllerInner::Remote(remote) => remote.supports_steering(),
        }
    }

    pub fn steer(
        &self,
        target: &Invocation,
        text: String,
    ) -> Result<mf_chat::PendingMessageId, ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.steer(target, text),
            ChatControllerInner::Remote(remote) => {
                remote.steer(target, text)?;
                Ok(NextTurnQueue::<String>::new(target.clone())
                    .enqueue("x".into())
                    .expect("placeholder id"))
            }
        }
    }

    pub fn steering(&self, target: &Invocation) -> Option<mf_chat::SteeringInbox> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.steering(target),
            ChatControllerInner::Remote(_) => None,
        }
    }

    pub fn supports_model_selection(&self) -> bool {
        match &self.inner {
            ChatControllerInner::Local(local) => local.supports_model_selection(),
            ChatControllerInner::Remote(remote) => remote.supports_model_selection(),
        }
    }

    pub fn initial_model(&self) -> Option<&str> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.initial_model(),
            ChatControllerInner::Remote(remote) => remote.initial_model(),
        }
    }

    pub fn loading_default_model(&self) -> bool {
        match &self.inner {
            ChatControllerInner::Local(local) => local.loading_default_model(),
            ChatControllerInner::Remote(remote) => remote.loading_default_model(),
        }
    }

    pub fn send(&self, command: ChatCommand) -> Result<(), ChatRunError> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.send(command),
            ChatControllerInner::Remote(remote) => remote.send(command),
        }
    }

    pub fn busy(&self) -> bool {
        match &self.inner {
            ChatControllerInner::Local(local) => local.busy(),
            ChatControllerInner::Remote(remote) => remote.busy(),
        }
    }

    pub fn cancel(&self) {
        match &self.inner {
            ChatControllerInner::Local(local) => local.cancel(),
            ChatControllerInner::Remote(remote) => remote.cancel(),
        }
    }

    pub fn try_event(&self) -> Option<ChatEvent> {
        match &self.inner {
            ChatControllerInner::Local(local) => local.try_event(),
            ChatControllerInner::Remote(remote) => remote.try_event(),
        }
    }

    pub fn close(self) -> Result<(), ChatRunError> {
        match self.inner {
            ChatControllerInner::Local(local) => local.close(),
            ChatControllerInner::Remote(remote) => remote.close(),
        }
    }
}

impl LocalChatController {
    fn open(launch: ChatLaunch) -> Result<Self, ChatRunError> {
        let (database, model_selection) = launch.open_database()?;
        let database = Arc::new(database);
        let supports_model_selection =
            Arc::new(AtomicBool::new(model_selection.supports_model_selection()));
        let loading_default_model = model_selection.needs_default_model();
        let initial_model = if loading_default_model {
            None
        } else {
            model_selection.display_model()
        };
        let model_selection_cancel = model_selection.cancellation();
        let (commands, input) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (output, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let preview = Arc::new(Mutex::new(Capture::default()));
        let compacting = ActiveCompaction::default();
        let steering = ActiveSteering::default();
        let supports_steering = Arc::new(AtomicBool::new(launch.contract.supports_steering));
        let next_turns = ActiveNextTurns::default();
        let controller = Controller {
            next_turns: next_turns.clone(),
            steering: steering.clone(),
            supports_steering: Arc::clone(&supports_steering),
            supports_model_selection: Arc::clone(&supports_model_selection),
            launch: Arc::new(launch),
            model_selection,
            database: Arc::clone(&database),
            input,
            output,
            closed: Arc::clone(&closed),
            busy: Arc::clone(&busy),
            cancel: Arc::clone(&cancel),
            retained: None,
            preview: preview.clone(),
            compacting: compacting.clone(),
        };
        let worker = thread::Builder::new()
            .name("mf-chat-controller".into())
            .spawn(move || controller.run())
            .context(IoSnafu {
                operation: "start chat controller",
            })?;
        Ok(Self {
            _database: database,
            next_turns,
            steering,
            supports_steering,
            commands,
            events,
            deferred: Mutex::new(None),
            preview,
            preview_revision: AtomicU64::new(0),
            compacting,
            presented_compacting: AtomicBool::new(false),
            presented_invocation: Mutex::new(None),
            supports_model_selection,
            initial_model,
            loading_default_model,
            model_selection_cancel,
            closed,
            busy,
            cancel,
            worker: Some(worker),
        })
    }
    /// Queue a new turn, not a command or an input to the in-flight executable.
    pub fn queue_next(
        &self,
        session_id: &str,
        text: String,
    ) -> Result<PendingMessageId, ChatRunError> {
        let mut next = self.next_turns.lock().unwrap();
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        ensure!(!self.cancel.load(Ordering::Acquire), CancelledSnafu);
        Ok(next
            .as_mut()
            .filter(|q| q.session_id() == session_id)
            .context(NextTurnClosedSnafu)?
            .enqueue(QueuedItem::Prompt(text.into()))?)
    }
    /// Reloads the workflow immediately when idle, or queues the reload behind the active turn
    /// in FIFO order with queued follow-up prompts.
    pub fn reload(&self) -> Result<ReloadDisposition, ChatRunError> {
        let mut next = self.next_turns.lock().unwrap();
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        if let Some(queue) = next.as_mut() {
            ensure!(!self.cancel.load(Ordering::Acquire), CancelledSnafu);
            let id = queue.enqueue(QueuedItem::Reload)?;
            return Ok(ReloadDisposition::Queued(Some(id)));
        }
        let queued = self.busy.load(Ordering::Acquire);
        drop(next);
        self.send(ChatCommand::Reload)?;
        Ok(if queued {
            ReloadDisposition::Queued(None)
        } else {
            ReloadDisposition::Started
        })
    }
    fn pending_next(&self, session_id: &str) -> Vec<(PendingMessageId, Arc<str>)> {
        self.next_turns
            .lock()
            .unwrap()
            .as_ref()
            .filter(|q| q.session_id() == session_id)
            .map_or_else(Vec::new, |q| {
                q.pending()
                    .map(|(id, item)| (*id, item.display_text()))
                    .collect()
            })
    }
    pub fn withdraw_next(&self, session_id: &str, id: PendingMessageId) -> Option<String> {
        self.next_turns
            .lock()
            .unwrap()
            .as_mut()
            .filter(|q| q.session_id() == session_id)?
            .withdraw(id)
            .map(|item| item.as_ref().to_owned())
    }
    pub fn withdraw_last_next(&self, session_id: &str) -> Option<String> {
        self.next_turns
            .lock()
            .unwrap()
            .as_mut()
            .filter(|q| q.session_id() == session_id)?
            .withdraw_last()
            .map(|item| item.as_ref().to_owned())
    }
    pub fn supports_steering(&self) -> bool {
        self.supports_steering.load(Ordering::Acquire)
    }
    /// Never route live input through the command queue blocked by the current invocation.
    pub fn steer(
        &self,
        target: &Invocation,
        text: String,
    ) -> Result<mf_chat::PendingMessageId, ChatRunError> {
        let inbox = self.steering(target).context(SteeringClosedSnafu)?;
        ensure!(
            !self.closed.load(Ordering::Acquire) && !self.cancel.load(Ordering::Acquire),
            SteeringClosedSnafu
        );
        Ok(inbox.submit(text)?)
    }
    pub fn steering(&self, target: &Invocation) -> Option<mf_chat::SteeringInbox> {
        self.steering
            .lock()
            .unwrap()
            .as_ref()
            .filter(|inbox| inbox.invocation() == target)
            .cloned()
    }
    pub fn supports_model_selection(&self) -> bool {
        self.supports_model_selection.load(Ordering::Acquire)
    }
    pub fn initial_model(&self) -> Option<&str> {
        self.initial_model.as_deref()
    }
    pub fn loading_default_model(&self) -> bool {
        self.loading_default_model
    }
    pub fn send(&self, command: ChatCommand) -> Result<(), ChatRunError> {
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let admission = matches!(
            command,
            ChatCommand::Submit { .. } | ChatCommand::Retry { .. }
        );
        if admission {
            ensure!(
                self.busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                BusySnafu
            );
            self.cancel.store(false, Ordering::Release);
        }
        let result = match self.commands.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => QueueFullSnafu.fail(),
            Err(TrySendError::Disconnected(_)) => ClosedSnafu.fail(),
        };
        if result.is_err() && admission {
            self.busy.store(false, Ordering::Release);
        }
        result
    }
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(inbox) = &*self.steering.lock().unwrap() {
            inbox.close();
        }
        self.model_selection_cancel.cancel_active();
    }
    pub fn try_event(&self) -> Option<ChatEvent> {
        let event = self
            .deferred
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.events.try_recv().ok());
        if let Some(ChatEvent::Submitted { invocation, .. }) = &event {
            *self.presented_invocation.lock().unwrap() = Some(invocation.clone());
            self.presented_compacting.store(false, Ordering::Release);
        }
        if matches!(event, Some(ChatEvent::Finished { .. }))
            && let Some(preview) = self.updated_preview()
        {
            *self.deferred.lock().unwrap() = event;
            return Some(preview);
        }
        if let Some(ChatEvent::Finished { invocation, .. }) = &event {
            let mut preview = self.preview.lock().unwrap();
            if preview.invocation.as_ref() == Some(invocation) {
                // The view already received the last preview, including any unfinished reply.
                let revision = preview.revision;
                *preview = Capture::default();
                preview.frame.revision = revision;
            }
            *self.presented_invocation.lock().unwrap() = None;
            self.presented_compacting.store(false, Ordering::Release);
        }
        event
            .or_else(|| self.updated_preview())
            .or_else(|| self.updated_compacting())
    }

    fn updated_compacting(&self) -> Option<ChatEvent> {
        let expected = self.presented_invocation.lock().unwrap().clone();
        let invocation = expected?;
        let state = self.compacting.lock().unwrap();
        let (owner, activity) = state.as_ref()?;
        if owner != &invocation {
            return None;
        }
        let active = activity.is_compacting();
        if self.presented_compacting.swap(active, Ordering::AcqRel) == active {
            return None;
        }
        Some(ChatEvent::Compacting { invocation, active })
    }

    fn updated_preview(&self) -> Option<ChatEvent> {
        let expected = self.presented_invocation.lock().unwrap().clone();
        let preview = self.preview.try_lock().ok()?;
        if expected.is_none() || preview.invocation != expected {
            return None;
        }
        if self.preview_revision.load(Ordering::Acquire) == preview.revision {
            return None;
        }
        self.preview_revision
            .store(preview.revision, Ordering::Release);
        if preview.segments.is_empty() && preview.warning.is_none() {
            return None;
        }
        preview
            .invocation
            .as_ref()
            .map(|invocation| ChatEvent::Preview {
                invocation: invocation.clone(),
                preview: preview.frame.clone(),
            })
    }
    pub fn close(mut self) -> Result<(), ChatRunError> {
        self.join_worker()
    }
    fn join_worker(&mut self) -> Result<(), ChatRunError> {
        self.closed.store(true, Ordering::Release);
        self.model_selection_cancel.cancel();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(result) => result?,
                Err(_) => return WorkerPanicSnafu.fail(),
            }
        }
        Ok(())
    }
}
impl Drop for LocalChatController {
    fn drop(&mut self) {
        let _ = self.join_worker();
    }
}

struct CapturedTurn {
    status: ExitStatus,
    reason: TurnExit,
    stderr: String,
    capture_error: Option<String>,
    reply: Option<ConversationResult>,
}

enum RetainedResponse {
    Ready(UncommittedCompletion),
    Exited(CapturedTurn),
}
struct Retained {
    invocation: Invocation,
    response: RetainedResponse,
}
struct Controller {
    next_turns: ActiveNextTurns,
    steering: ActiveSteering,
    supports_steering: Arc<AtomicBool>,
    supports_model_selection: Arc<AtomicBool>,
    launch: Arc<ChatLaunch>,
    model_selection: ModelSelection,
    database: Arc<ChatDatabase>,
    input: Receiver<ChatCommand>,
    output: SyncSender<ChatEvent>,
    closed: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    retained: Option<Retained>,
    preview: Arc<Mutex<Capture>>,
    compacting: ActiveCompaction,
}

impl Controller {
    fn emit(&self, event: ChatEvent) {
        emit(&self.output, &self.closed, event);
    }

    fn discover_default_model(&mut self) {
        let update = self.model_selection.discover_default_model();
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        self.emit(ChatEvent::ModelSelected {
            model: update.model,
            context_window: update.context_window,
            automatic: true,
            warning: update.warning,
        });
    }
}

fn emit(output: &SyncSender<ChatEvent>, closed: &AtomicBool, mut event: ChatEvent) {
    while !closed.load(Ordering::Acquire) {
        match output.try_send(event) {
            Ok(()) => return,
            Err(TrySendError::Full(pending)) => event = pending,
            Err(TrySendError::Disconnected(_)) => return,
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl Controller {
    fn run(mut self) -> Result<(), ChatRunError> {
        if self.model_selection.needs_default_model() && !self.closed.load(Ordering::Acquire) {
            self.discover_default_model();
        } else if !self.closed.load(Ordering::Acquire)
            && let Some(model) = self.model_selection.display_model()
            && let Some(window) = self.model_selection.probe_context_window(&model)
            && !self.closed.load(Ordering::Acquire)
        {
            self.emit(ChatEvent::ContextWindow {
                model,
                context_window: Some(window),
            });
        }
        while !self.closed.load(Ordering::Acquire) {
            match self.input.recv_timeout(Duration::from_millis(50)) {
                Ok(command) => {
                    if self.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let admission = matches!(
                        command,
                        ChatCommand::Submit { .. } | ChatCommand::Retry { .. }
                    );
                    if let Err(source) = self.command(command) {
                        if self.closed.load(Ordering::Acquire) {
                            if matches!(source, ChatRunError::Cancelled) {
                                break;
                            }
                            return Err(source);
                        }
                        if admission {
                            self.busy.store(self.retained.is_some(), Ordering::Release);
                        }
                        self.emit(ChatEvent::Error { admission, source });
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if self.retained.is_some() {
            self.recover(true)?;
        }
        Ok(())
    }
    fn command(&mut self, command: ChatCommand) -> Result<(), ChatRunError> {
        match command {
            ChatCommand::ListSessions { after } => {
                self.emit(ChatEvent::Sessions(
                    self.database.list_sessions(false, PAGE_SIZE, after)?,
                ));
            }
            ChatCommand::Load { session_id, before } => {
                let session = self.database.session(&session_id)?;
                self.present_page(&session, before)?;
            }
            ChatCommand::ListModels => {
                let result = self
                    .model_selection
                    .list_models()
                    .map_err(|error| error.to_string());
                if !self.closed.load(Ordering::Acquire) {
                    self.emit(ChatEvent::Models(result));
                }
            }
            ChatCommand::SelectModel { model } => {
                ensure!(self.retained.is_none(), BusySnafu);
                let needs_probe = self.model_selection.cached_context_window(&model).is_none();
                let update = self.model_selection.select_model(&model)?;
                self.emit(ChatEvent::ModelSelected {
                    model: update.model,
                    context_window: update.context_window,
                    automatic: false,
                    warning: update.warning,
                });
                if needs_probe
                    && let Some(window) = self.model_selection.probe_context_window(&model)
                    && !self.closed.load(Ordering::Acquire)
                {
                    self.emit(ChatEvent::ContextWindow {
                        model,
                        context_window: Some(window),
                    });
                }
            }
            ChatCommand::Submit { session_id, prompt } => {
                ensure!(
                    !prompt.trim().is_empty(),
                    OptionsSnafu {
                        reason: "prompt must not be empty"
                    }
                );
                ensure!(self.retained.is_none(), BusySnafu);
                let session = if let Some(id) = session_id {
                    self.database.session(&id)?
                } else {
                    self.database.create_session_from_prompt(
                        &self.launch.options.profile,
                        &prompt,
                        48,
                    )?
                };
                self.submit(session, prompt, None)?;
            }
            ChatCommand::Retry { turn_id } => {
                ensure!(self.retained.is_none(), BusySnafu);
                let (turn, prompt) = self.database.retry_prompt(&turn_id)?;
                self.submit(
                    self.database.session(&turn.session_id)?,
                    prompt,
                    Some(turn_id),
                )?;
            }
            ChatCommand::Save => self.recover(false)?,
            ChatCommand::Abandon => self.recover(true)?,
            ChatCommand::Reload => self.reload()?,
        }
        Ok(())
    }
    fn reload(&mut self) -> Result<(), ChatRunError> {
        ensure!(self.retained.is_none(), BusySnafu);
        self.model_selection.cancellation().cancel_active();
        let (launch, mut model_selection) =
            self.launch.reload_with_selection(&self.model_selection)?;
        crate::run::ObservationView::new(launch.runner.description())?;
        let warning = model_selection
            .commit_startup_preferences()
            .err()
            .map(|error| error.to_string());
        let supports_steering = launch.contract.supports_steering;
        let supports_model_selection = model_selection.supports_model_selection();
        let loading_default_model = model_selection.needs_default_model();
        let model = if loading_default_model {
            None
        } else {
            model_selection.display_model()
        };
        let context_window = model
            .as_deref()
            .and_then(|active| model_selection.cached_context_window(active).flatten());
        let workflow_name = launch
            .executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let description = Box::new(launch.runner.description().clone());
        self.supports_steering
            .store(supports_steering, Ordering::Release);
        self.supports_model_selection
            .store(supports_model_selection, Ordering::Release);
        self.launch = Arc::new(launch);
        self.model_selection = model_selection;
        self.emit(ChatEvent::Reloaded {
            description,
            supports_steering,
            supports_model_selection,
            model: model.clone(),
            context_window,
            loading_default_model,
            workflow_name,
            warning,
        });
        if self.model_selection.needs_default_model() && !self.closed.load(Ordering::Acquire) {
            self.discover_default_model();
        } else if !self.closed.load(Ordering::Acquire)
            && let Some(active) = model
            && let Some(window) = self.model_selection.probe_context_window(&active)
            && !self.closed.load(Ordering::Acquire)
        {
            self.emit(ChatEvent::ContextWindow {
                model: active,
                context_window: Some(window),
            });
        }
        Ok(())
    }
    fn flush_final_preview(&self, invocation: &Invocation) {
        let preview = self.preview.lock().unwrap().frame.clone();
        if !preview.segments.is_empty() || preview.warning.is_some() {
            let _ = self.output.try_send(ChatEvent::Preview {
                invocation: invocation.clone(),
                preview,
            });
        }
    }
    fn next_queue_step(
        &self,
        committed: Option<&mf_chat::Completion>,
        allow_continue: bool,
    ) -> QueueStep {
        let mut active = self.next_turns.lock().unwrap();
        let queue = active.as_mut().expect("worker owns the session queue");
        let may_continue = allow_continue
            && !self.cancel.load(Ordering::Acquire)
            && !self.closed.load(Ordering::Acquire);
        let may_reload = may_continue && self.retained.is_none();
        if may_reload {
            let mut took_reload = false;
            while queue
                .take_front_if(|item| matches!(item, QueuedItem::Reload))
                .is_some()
            {
                took_reload = true;
            }
            if took_reload {
                return QueueStep::Reload;
            }
        }
        if let Some(next) = queue.advance(committed.filter(|_| may_continue)) {
            return QueueStep::Prompt(next);
        }
        let unsent = queued_prompts(queue.stop());
        *active = None;
        QueueStep::Stop(unsent)
    }
    fn present_page(&self, session: &Session, before: Option<i64>) -> Result<(), ChatRunError> {
        let end = before.unwrap_or(session.next_sequence);
        let end = end.clamp(0, session.next_sequence);
        let page = self
            .database
            .display_range(&session.id, (end - PAGE_SIZE as i64).max(0)..end)?;
        self.emit(ChatEvent::Loaded {
            session: session.clone(),
            page,
            context_tokens: self.database.context_tokens(&session.id)?,
        });
        Ok(())
    }

    fn submit(
        &mut self,
        mut session: Session,
        mut prompt: String,
        mut retry_of: Option<String>,
    ) -> Result<(), ChatRunError> {
        let mut invocation = Invocation::new(&session.id);
        *self.next_turns.lock().unwrap() = Some(NextTurnQueue::new(invocation.clone()));
        let mut queued = false;
        loop {
            let admitted = Arc::new(AtomicBool::new(false));
            let result = (|| {
                if queued {
                    session = self.database.session(&session.id)?;
                    // Show the committed predecessor even while the next runner occupies the command lane.
                    if let Err(source) = self.present_page(&session, None) {
                        self.emit(ChatEvent::Error {
                            admission: false,
                            source,
                        });
                    }
                }
                self.execute_turn(
                    &session,
                    &invocation,
                    &prompt,
                    retry_of.take(),
                    queued,
                    admitted.clone(),
                )
            })();
            let committed = match &result {
                Ok(ChatEvent::Finished {
                    resolution:
                        Ok(ReconciledCompletion {
                            state: CompletionState::Committed(saved),
                            ..
                        }),
                    ..
                }) => Some(saved.clone()),
                _ => None,
            };
            let finished = match result {
                Ok(finished) => finished,
                Err(source) => {
                    let mut unsent = Vec::new();
                    if queued && !admitted.load(Ordering::Acquire) {
                        unsent.push(std::mem::take(&mut prompt));
                    }
                    {
                        let mut active = self.next_turns.lock().unwrap();
                        if let Some(queue) = active.as_mut() {
                            unsent.extend(queued_prompts(queue.stop()));
                        }
                        *active = None;
                    }
                    if !unsent.is_empty() {
                        self.emit(ChatEvent::UnsentNextTurns {
                            session_id: session.id.clone(),
                            prompts: unsent,
                        });
                    }
                    return Err(source);
                }
            };
            let next = match self.next_queue_step(committed.as_ref(), true) {
                QueueStep::Reload => {
                    self.flush_final_preview(&invocation);
                    self.emit(finished);
                    let mut reload_failed = false;
                    loop {
                        if let Err(source) = self.reload() {
                            self.emit(ChatEvent::Error {
                                admission: false,
                                source,
                            });
                            reload_failed = true;
                        }
                        match self.next_queue_step(committed.as_ref(), !reload_failed) {
                            QueueStep::Reload => continue,
                            QueueStep::Prompt(next) => {
                                self.emit(ChatEvent::NextTurnClaimed {
                                    id: next.id,
                                    invocation: next.invocation.clone(),
                                });
                                break Some(next);
                            }
                            QueueStep::Stop(unsent) => {
                                if !unsent.is_empty() {
                                    self.emit(ChatEvent::UnsentNextTurns {
                                        session_id: session.id.clone(),
                                        prompts: unsent,
                                    });
                                }
                                self.busy.store(self.retained.is_some(), Ordering::Release);
                                break None;
                            }
                        }
                    }
                }
                QueueStep::Prompt(next) => {
                    self.emit(ChatEvent::NextTurnClaimed {
                        id: next.id,
                        invocation: next.invocation.clone(),
                    });
                    // Preserve the final frame before the next invocation replaces the live capture.
                    self.flush_final_preview(&invocation);
                    self.emit(finished);
                    Some(next)
                }
                QueueStep::Stop(unsent) => {
                    if !unsent.is_empty() {
                        self.emit(ChatEvent::UnsentNextTurns {
                            session_id: session.id.clone(),
                            prompts: unsent,
                        });
                    }
                    self.busy.store(self.retained.is_some(), Ordering::Release);
                    self.emit(finished);
                    None
                }
            };
            let Some(next) = next else {
                return Ok(());
            };
            invocation = next.invocation;
            prompt = match next.message {
                QueuedItem::Prompt(text) => text.to_string(),
                QueuedItem::Reload => unreachable!("front reloads are drained before advance"),
            };
            queued = true;
        }
    }

    fn execute_turn(
        &mut self,
        session: &Session,
        invocation: &Invocation,
        prompt: &str,
        retry_of: Option<String>,
        queued_prompt: bool,
        admitted: Arc<AtomicBool>,
    ) -> Result<ChatEvent, ChatRunError> {
        ensure!(
            !self.cancel.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire),
            CancelledSnafu
        );
        let parameters = mf_runtime::resolve_workflow_inputs(
            &self.launch.contract.parameters,
            self.model_selection.effective_parameters(),
            |name| std::env::var_os(name),
        )?;
        if self.launch.contract.has_previews() {
            self.preview
                .lock()
                .unwrap()
                .begin(&self.database, invocation.clone());
        }
        let captured = Arc::new(Mutex::new(None));
        let cancellation = mf_runtime::StreamCancellation::default();
        let backend = ExternalBackend {
            launch: Arc::clone(&self.launch),
            parameters,
            terminal: Some(TerminalTurn {
                cancellation: cancellation.clone(),
                output: self.output.clone(),
                closed: Arc::clone(&self.closed),
                cancel: Arc::clone(&self.cancel),
                preview: Arc::clone(&self.preview),
                captured: Arc::clone(&captured),
            }),
        };
        let request = mf_chat::nodes::BeginTurnInputs {
            database_path: self
                .database
                .path()
                .to_str()
                .context(OptionsSnafu {
                    reason: "database path must be UTF-8",
                })?
                .into(),
            session_id: session.id.clone(),
            turn_id: invocation.turn_id.clone(),
            call_id: invocation.call_id.clone(),
            prompt: prompt.into(),
            model: mf_chat::ModelIdentity {
                profile: session.profile.clone(),
                model: None,
            },
            retry_of,
            result_alternatives: Some(self.launch.contract.alternatives),
        };
        let preview_consumer = self.launch.contract.has_previews().then(|| {
            let capture = self.preview.clone();
            let seal = self.preview.clone();
            let outer = cancellation.clone();
            let closed = self.closed.clone();
            let cancel = self.cancel.clone();
            mf_chat::PreviewConsumer::new(move |event, cancellation| {
                if cancel.load(Ordering::Acquire) || closed.load(Ordering::Acquire) {
                    outer.cancel(
                        mf_runtime::StreamExecutionSnafu {
                            message: "chat request cancelled",
                        }
                        .build(),
                    );
                }
                if let Some(error) = outer.failure().or_else(|| cancellation.failure()) {
                    return Err(error.into());
                }
                capture.lock().unwrap().deliver(event)
            })
            .with_draft_seal(move || seal.lock().unwrap().seal())
        });
        let compaction = mf_chat::CompactionActivity::default();
        *self.compacting.lock().unwrap() = Some((invocation.clone(), compaction.clone()));
        let inbox = self
            .launch
            .contract
            .supports_steering
            .then(|| mf_chat::SteeringInbox::new(invocation.clone()));
        *self.steering.lock().unwrap() = inbox.clone();
        let submitted = ChatEvent::Submitted {
            session: session.clone(),
            invocation: invocation.clone(),
            prompt: prompt.into(),
        };
        let output = self.output.clone();
        let closed = self.closed.clone();
        let resolution = mf_chat::workflow::run_observed_conversation(
            &self.database,
            request,
            Arc::new(backend),
            cancellation,
            true,
            &mf_chat::CompactionConfig::default(),
            None,
            mf_chat::workflow::ConversationPresentation {
                queued_prompt,
                on_admitted: Some(Box::new(move || {
                    admitted.store(true, Ordering::Release);
                    emit(&output, &closed, submitted);
                })),
                steering: inbox,
                preview: preview_consumer,
                context_windows: self.model_selection.context_windows(),
                tools: None,
                compaction,
            },
        );
        let ended = self.steering.lock().unwrap().take();
        if let Some(inbox) = ended {
            inbox.close();
            let prompts = inbox.take_unsent();
            if !prompts.is_empty() {
                self.emit(ChatEvent::UnsentSteering {
                    invocation: invocation.clone(),
                    prompts,
                });
            }
        }
        // A captured result may need save-only recovery without visiting the finish node.
        if matches!(
            &resolution,
            Err(_)
                | Ok(ReconciledCompletion {
                    state: CompletionState::Uncommitted(_),
                    ..
                })
        ) {
            self.preview.lock().unwrap().seal();
        }
        self.compacting.lock().unwrap().take();
        let Some(outcome) = captured
            .lock()
            .expect("capture state was not poisoned")
            .take()
        else {
            let mut resolution = resolution?;
            ensure!(
                !self.cancel.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire),
                CancelledSnafu
            );
            return Err(resolution.diagnostics.remove(0).into());
        };
        let status = Some(outcome.status);
        let stderr = outcome.stderr.clone();
        let capture_error = outcome.capture_error.clone();
        self.retained = match &resolution {
            Ok(ReconciledCompletion {
                state: CompletionState::Uncommitted(pending),
                ..
            }) => Some(Retained {
                invocation: invocation.clone(),
                response: RetainedResponse::Ready(pending.clone()),
            }),
            Err(_) => Some(Retained {
                invocation: invocation.clone(),
                response: RetainedResponse::Exited(outcome),
            }),
            _ => None,
        };
        Ok(ChatEvent::Finished {
            invocation: invocation.clone(),
            resolution,
            status,
            stderr,
            capture_error,
        })
    }
    fn recover(&mut self, abandon: bool) -> Result<(), ChatRunError> {
        let retained = self.retained.as_ref().context(MissingReplySnafu)?;
        let invocation = retained.invocation.clone();
        let mut resolution = match &retained.response {
            RetainedResponse::Ready(pending) => ReconciledCompletion {
                state: CompletionState::Uncommitted(pending.clone()),
                diagnostics: vec![],
            },
            RetainedResponse::Exited(exit) => self.database.reconcile_result(
                &invocation,
                exit.reply.clone().map(Ok),
                exit.reason,
                if exit.stderr.is_empty() {
                    "runner exited without completion"
                } else {
                    &exit.stderr
                },
            )?,
        };
        if let CompletionState::Uncommitted(pending) = resolution.state {
            self.retained.as_mut().unwrap().response = RetainedResponse::Ready(pending.clone());
            resolution.state = if abandon {
                self.database.abandon_recovered(&pending)?;
                self.database
                    .reconcile_result(&invocation, None, TurnExit::Cancelled, "reply discarded")?
                    .state
            } else {
                CompletionState::Committed(self.database.save_recovered(pending)?)
            };
        }
        self.retained = None;
        self.busy.store(false, Ordering::Release);
        self.emit(ChatEvent::Finished {
            invocation,
            resolution: Ok(resolution),
            status: None,
            stderr: String::new(),
            capture_error: None,
        });
        Ok(())
    }
}

struct ExternalBackend {
    launch: Arc<ChatLaunch>,
    parameters: mf_runtime::WorkflowArguments,
    terminal: Option<TerminalTurn>,
}

struct TerminalTurn {
    cancellation: mf_runtime::StreamCancellation,
    output: SyncSender<ChatEvent>,
    closed: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    preview: Arc<Mutex<Capture>>,
    captured: Arc<Mutex<Option<CapturedTurn>>>,
}

impl mf_chat::ConversationBackend for ExternalBackend {
    fn supports_steering(&self) -> bool {
        self.launch.contract.supports_steering
    }
    fn registered_workflow(
        &self,
    ) -> Option<(
        &mf_runtime::WorkflowManifest,
        &mf_runtime::WorkflowArguments,
    )> {
        Some((self.launch.runner.manifest(), &self.parameters))
    }

    fn builtin_title_parameters(&self) -> Option<mf_runtime::WorkflowArguments> {
        self.launch
            .contract
            .builtin_title_parameters(&self.parameters)
    }

    fn builtin_compaction_parameters(&self) -> Option<mf_runtime::WorkflowArguments> {
        self.launch
            .contract
            .builtin_compaction_parameters(&self.parameters)
    }

    fn invoke(
        &self,
        invocation: &Invocation,
        request: mf_chat::ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        preview: Option<&mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), mf_chat::ChatError>>,
        observer: Option<&mf_telemetry::observation::Observer>,
    ) -> Result<mf_chat::ConversationResult, mf_chat::ChatError> {
        self.invoke_with_callbacks(
            invocation,
            request,
            context,
            preview,
            observer,
            Default::default(),
        )
    }
    fn invoke_with_callbacks(
        &self,
        _: &Invocation,
        _: mf_chat::ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        preview: Option<&mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), mf_chat::ChatError>>,
        _: Option<&mf_telemetry::observation::Observer>,
        callbacks: mf_runtime::callback::HostCallbacks,
    ) -> Result<mf_chat::ConversationResult, mf_chat::ChatError> {
        let mut decoder = mf_chat::contract::ConversationOutputDecoder::new(&self.launch.contract);
        let execution = self.execute(context, preview, callbacks, &mut decoder);
        let failure = match execution.as_ref().err() {
            Some(RunnerError::Cancelled { .. }) => TurnExit::Cancelled,
            Some(RunnerError::Run {
                source: RunError::Supervise { .. },
            }) => TurnExit::Interrupted,
            _ => TurnExit::Failed,
        };
        let RunnerCompletion {
            outcome,
            protocol_failure,
        } = execution.boxed().context(mf_chat::BackendSnafu {
            outcome: failure,
            reply: None,
        })?;
        let response = decoder.finish().map(|mut response| {
            outcome.call_events.apply(&mut response.usages);
            response
        });
        let invalid_records = response.is_err() && outcome.capture_failure.is_none();
        let reason = if (protocol_failure.is_some() || invalid_records)
            && context.cancellation().failure().is_none()
            && !self.terminal.as_ref().is_some_and(TerminalTurn::cancelled)
        {
            TurnExit::Failed
        } else if outcome.interrupted {
            TurnExit::Cancelled
        } else if outcome.status.code().is_none() {
            TurnExit::Interrupted
        } else {
            TurnExit::Failed
        };
        let failure: Option<Box<dyn std::error::Error + Send + Sync>> =
            if let Some(error) = protocol_failure {
                Some(error.into())
            } else if let Some(error) = outcome.capture_failure {
                Some(error.into())
            } else if !outcome.status.success() && !invalid_records {
                Some(
                    mf_chat::CaptureSnafu {
                        message: "workflow process exited unsuccessfully",
                    }
                    .build()
                    .into(),
                )
            } else {
                None
            };
        // Once the pipes and session have drained, recovery only needs a validated reply.
        if let Some(terminal) = &self.terminal {
            *terminal
                .captured
                .lock()
                .expect("capture state was not poisoned") = Some(CapturedTurn {
                status: outcome.status,
                reason,
                stderr: outcome.stderr,
                capture_error: outcome.capture_error,
                reply: response.as_ref().ok().cloned(),
            });
        }
        let (result, reply) = match failure {
            Some(error) => (Err(error), response.ok().map(Box::new)),
            None => (response.boxed(), None),
        };
        result.context(mf_chat::BackendSnafu {
            outcome: reason,
            reply,
        })
    }
}

impl TerminalTurn {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
    }
}

impl ExternalBackend {
    fn execute(
        &self,
        context: &mut mf_runtime::ExecutionContext,
        mut preview: Option<
            &mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), mf_chat::ChatError>,
        >,
        callbacks: mf_runtime::callback::HostCallbacks,
        decoder: &mut mf_chat::contract::ConversationOutputDecoder,
    ) -> Result<RunnerCompletion<mf_chat::ChatError>, RunnerError> {
        RunnerInvocation {
            runner: &self.launch.runner,
            arguments: context.workflow_arguments(),
            verbose: self.launch.options.run.verbose,
            snapshots: self.terminal.is_some(),
            host_io: Some(context.portals()),
            callbacks,
        }
        .run_batches(
            context.cancellation(),
            |observation| {
                if let Some(terminal) = &self.terminal {
                    emit(
                        &terminal.output,
                        &terminal.closed,
                        ChatEvent::Observing(observation),
                    );
                }
            },
            |records| {
                // Stage only validated output; the view publishes a handle only on its
                // corresponding application Flow receipt, which may arrive after settlement.
                let mut batch = Vec::new();
                let mut forward =
                    |batch: &mut Vec<mf_chat::PreviewDelta>| -> Result<(), mf_chat::ChatError> {
                        if batch.is_empty() {
                            return Ok(());
                        }
                        if let Some(consume) = preview.as_mut() {
                            if let Some(terminal) = &self.terminal {
                                terminal.preview.lock().unwrap().stage(batch);
                            }
                            for delta in batch.drain(..) {
                                consume(delta)?;
                            }
                        } else {
                            batch.clear();
                        }
                        Ok(())
                    };
                for record in records {
                    match decoder.accept(record) {
                        Ok(Some(delta)) => batch.push(delta),
                        Ok(None) => continue,
                        Err(error) => {
                            forward(&mut batch)?;
                            return Err(error);
                        }
                    }
                    if batch.len() == 32 {
                        forward(&mut batch)?;
                    }
                }
                forward(&mut batch)
            },
            || {
                if let Some(terminal) = &self.terminal
                    && terminal.cancelled()
                {
                    terminal.cancellation.cancel(
                        mf_runtime::StreamExecutionSnafu {
                            message: "chat request cancelled",
                        }
                        .build(),
                    );
                    return true;
                }
                false
            },
        )
    }
}

#[cfg(test)]
mod tests;
