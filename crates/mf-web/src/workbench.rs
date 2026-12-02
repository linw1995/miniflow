use crate::{history, preview::LivePreview};
use mf_chat::{ChatError, ChatHost, ChatJob, QueuedTurn, UncommittedCompletion};
use mf_web_protocol::{
    Action, History, HistoryBlock, MAX_INPUT_BYTES, Phase, PreviewBlock, Reply, Request,
    ReturnedInput, Session, Snapshot,
};
use snafu::{OptionExt, Snafu, ensure};
use std::{collections::VecDeque, time::Instant};

#[derive(Debug, Snafu)]
pub enum Error {
    #[snafu(transparent)]
    Chat { source: ChatError },
    #[snafu(display("The workbench changed. Refresh its state before trying again."))]
    Stale,
    #[snafu(display("{reason}"))]
    Invalid { reason: &'static str },
}

struct Active {
    job: ChatJob,
    prompt: String,
    preview: LivePreview,
    started: Instant,
}

struct Followup {
    receipt: QueuedTurn,
    text: String,
    preview: LivePreview,
}

/// One local workbench. SQLite and execution handles never cross into the browser.
pub struct Workbench {
    host: ChatHost,
    workflow: String,
    profile: String,
    session: Option<Session>,
    turn: Option<String>,
    phase: Phase,
    active: Option<Active>,
    followups: VecDeque<Followup>,
    returned: VecDeque<ReturnedInput>,
    retained: Option<Box<UncommittedCompletion>>,
    elapsed: Option<u64>,
    stopped_preview: Vec<PreviewBlock>,
    detail: Option<String>,
    revision: u64,
    history_version: u64,
}

impl Workbench {
    pub fn new(host: ChatHost, workflow: String, profile: String) -> Self {
        Self {
            host,
            workflow,
            profile,
            session: None,
            turn: None,
            phase: Phase::Ready,
            active: None,
            followups: VecDeque::new(),
            returned: VecDeque::new(),
            retained: None,
            elapsed: None,
            stopped_preview: Vec::new(),
            detail: None,
            revision: 1,
            history_version: 1,
        }
    }

    pub fn handle(&mut self, request: Request) -> Result<Reply, Error> {
        self.advance();
        match request {
            Request::State { history } => self.snapshot(history),
            Request::History { session, block } => {
                ensure!(
                    self.session.as_ref().is_some_and(|s| s.id == session),
                    StaleSnafu
                );
                Ok(Reply::History(self.history(block)?))
            }
            Request::Sessions { after } => {
                let page = self.host.database().list_sessions(false, 32, after)?;
                Ok(Reply::Sessions {
                    items: page
                        .sessions
                        .into_iter()
                        .filter(|s| s.profile == self.profile)
                        .map(|s| Session {
                            id: s.id,
                            title: s.title,
                        })
                        .collect(),
                    next: page.next_after,
                })
            }
            Request::Apply { revision, action } => {
                ensure!(revision == self.revision, StaleSnafu);
                let known = self.history_version;
                self.apply(action)?;
                self.revision += 1;
                self.snapshot(Some(known))
            }
        }
    }

    fn apply(&mut self, action: Action) -> Result<(), Error> {
        ensure!(
            self.returned.is_empty() || matches!(action, Action::AcceptReturned { .. }),
            InvalidSnafu {
                reason: "Return pending input to the editor first."
            }
        );
        match action {
            Action::New | Action::Switch { .. } => {
                self.require_idle()?;
                let mut latest = None;
                self.session = if let Action::Switch { id } = action {
                    let s = self.host.database().session(&id)?;
                    ensure!(
                        !s.archived && s.profile == self.profile,
                        InvalidSnafu {
                            reason: "Session unavailable for this profile."
                        }
                    );
                    if s.next_sequence > 0 {
                        let tail = self.host.database().display_page(
                            &s.id,
                            1,
                            Some(s.next_sequence - 2),
                        )?;
                        if let Some(row) = tail.messages.first() {
                            latest = Some(self.host.database().turn(&row.turn_id)?);
                        }
                    }
                    Some(Session {
                        id: s.id,
                        title: s.title,
                    })
                } else {
                    None
                };
                self.turn = latest.as_ref().map(|t| t.id.clone());
                self.elapsed = latest.as_ref().and_then(stored_elapsed);
                self.phase = match latest.as_ref().map(|t| t.state.as_str()) {
                    Some("succeeded") => Phase::Succeeded,
                    Some("cancelled" | "interrupted") => Phase::Cancelled,
                    Some("failed") => Phase::Failed,
                    _ => Phase::Ready,
                };
                self.detail = latest.and_then(|t| t.error);
                self.stopped_preview.clear();
                self.history_version += 1;
            }
            Action::Send { text } => {
                self.require_idle()?;
                validate_input(&text)?;
                if self.session.is_none() {
                    let title = text
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(72)
                        .collect();
                    let s = self.host.database().create_provisional_session(
                        &self.profile,
                        None,
                        title,
                    )?;
                    self.session = Some(Session {
                        id: s.id,
                        title: s.title,
                    });
                    self.history_version += 1;
                }
                let (consumer, preview) = LivePreview::subscribe();
                let job = self.host.submit_with_preview(
                    &self.session.as_ref().unwrap().id,
                    &text,
                    consumer,
                )?;
                self.begin(job, text, preview);
            }
            Action::Queue { text } => {
                validate_input(&text)?;
                let id = &self.running()?.job.invocation().session_id;
                let (consumer, preview) = LivePreview::subscribe();
                let receipt = self
                    .host
                    .queue_next_with_preview(id, text.clone(), consumer)?;
                self.followups.push_back(Followup {
                    receipt,
                    text,
                    preview,
                });
            }
            Action::Steer { text } => {
                validate_input(&text)?;
                self.running()?.job.steer(text)?;
            }
            Action::Withdraw { steering } => {
                let run = self.running()?;
                let text = if steering {
                    run.job.steering().and_then(|inbox| inbox.withdraw_last())
                } else if let Some(next) = self.followups.back() {
                    let text = self
                        .host
                        .withdraw_next(&run.job.invocation().session_id, next.receipt.id);
                    if text.is_some() {
                        self.followups.pop_back();
                    }
                    text
                } else {
                    None
                }
                .context(InvalidSnafu {
                    reason: "There is no unclaimed input to withdraw.",
                })?;
                self.restore([text]);
            }
            Action::Cancel => {
                self.running()?.job.cancel();
                self.phase = Phase::Stopping;
            }
            Action::Retry => {
                ensure!(
                    matches!(self.phase, Phase::Failed | Phase::Cancelled),
                    InvalidSnafu {
                        reason: "Only a failed or cancelled turn can be retried."
                    }
                );
                let id = self.turn.as_deref().context(StaleSnafu)?;
                let (_, text) = self.host.database().retry_prompt(id)?;
                let (consumer, preview) = LivePreview::subscribe();
                let job = self.host.retry_with_preview(id, consumer)?;
                self.begin(job, text, preview);
            }
            Action::Save | Action::Discard => {
                let pending = self.retained.as_deref().context(InvalidSnafu {
                    reason: "There is no unsaved terminal result.",
                })?;
                if matches!(action, Action::Save) {
                    let saved = self.host.retry_completion(pending.clone())?;
                    self.phase = if saved.result.status == "succeeded" {
                        Phase::Succeeded
                    } else {
                        Phase::Failed
                    };
                    self.detail = saved.result.error;
                } else {
                    self.host.database().abandon_recovered(pending)?;
                    self.phase = Phase::Cancelled;
                    self.detail = Some("Unsaved result discarded.".into());
                }
                self.retained = None;
                self.stopped_preview.clear();
                self.history_version += 1;
            }
            Action::AcceptReturned { id } => {
                ensure!(
                    self.returned.front().is_some_and(|r| r.id == id),
                    StaleSnafu
                );
                self.returned.pop_front();
            }
        }
        Ok(())
    }

    fn require_idle(&self) -> Result<(), Error> {
        ensure!(
            self.active.is_none() && self.retained.is_none(),
            InvalidSnafu {
                reason: "Finish the active turn or resolve the unsaved reply first."
            }
        );
        Ok(())
    }

    fn running(&self) -> Result<&Active, Error> {
        ensure!(self.phase == Phase::Running, StaleSnafu);
        self.active.as_ref().context(StaleSnafu)
    }

    fn begin(&mut self, job: ChatJob, prompt: String, preview: LivePreview) {
        self.turn = Some(job.invocation().turn_id.clone());
        self.active = Some(Active {
            job,
            prompt,
            preview,
            started: Instant::now(),
        });
        self.phase = Phase::Running;
        self.elapsed = None;
        self.detail = None;
        self.stopped_preview.clear();
        self.history_version += 1;
    }

    fn restore(&mut self, texts: impl IntoIterator<Item = String>) {
        let text = texts.into_iter().collect::<Vec<_>>().join("\n\n");
        if !text.is_empty() {
            self.revision += 1;
            self.returned.push_back(ReturnedInput {
                id: self.revision,
                text,
            });
        }
    }

    fn advance(&mut self) {
        let Some(run) = &mut self.active else { return };
        if !run.job.poll() {
            return;
        }
        let run = self.active.take().expect("polled active job");
        let inbox = run.job.steering().cloned();
        let stored = self.host.database().turn(&run.job.invocation().turn_id);
        let not_admitted = matches!(stored, Err(ChatError::TurnMissing { .. }));
        let turn = stored.ok();
        self.elapsed = turn.as_ref().and_then(stored_elapsed);
        self.revision += 1;
        self.history_version += 1;
        let result = run.job.join();
        let mut returned = inbox.map(|i| i.take_unsent()).unwrap_or_default();
        match result {
            Ok(saved) if saved.result.status != "succeeded" => {
                self.phase = Phase::Failed;
                self.detail = saved.result.error;
            }
            Ok(_) => {
                self.phase = Phase::Succeeded;
                self.detail = None;
                if let Some(next) = self.followups.pop_front() {
                    // The host has already committed or closed this handoff before join returns.
                    match next.receipt.wait() {
                        Ok(job) => self.begin(job, next.text, next.preview),
                        Err(_) => returned.push(next.text),
                    }
                }
            }
            Err(ChatError::Uncommitted { pending, .. }) => {
                self.stopped_preview = pending
                    .completion
                    .result
                    .final_text()
                    .filter(|text| !text.is_empty())
                    .map(|text| PreviewBlock::Text {
                        text: history::clipped(text.to_owned()),
                    })
                    .into_iter()
                    .collect();
                self.retained = Some(pending);
                self.phase = Phase::Unsaved;
                self.detail =
                    Some("The terminal result is in memory. Saving retries storage only.".into());
            }
            Err(error) => {
                self.phase = if turn
                    .as_ref()
                    .is_some_and(|t| matches!(t.state.as_str(), "cancelled" | "interrupted"))
                {
                    self.stopped_preview = run.preview.blocks();
                    Phase::Cancelled
                } else {
                    Phase::Failed
                };
                self.detail = Some(history::clipped(
                    turn.and_then(|t| t.error)
                        .unwrap_or_else(|| error.to_string()),
                ));
                if not_admitted || matches!(error, ChatError::NextTurnAdmission { .. }) {
                    self.turn = None;
                    returned.insert(0, run.prompt);
                }
            }
        }
        if self.active.is_none() {
            returned.extend(self.followups.drain(..).map(|next| next.text));
        }
        self.restore(returned);
    }

    fn history(&mut self, block: HistoryBlock) -> Result<History, Error> {
        let Some(selected) = &mut self.session else {
            return Ok(History::default());
        };
        let db = self.host.database();
        let session = db.session(&selected.id)?;
        selected.title.clone_from(&session.title);
        Ok(history::load(
            db,
            &session,
            block,
            self.active
                .as_ref()
                .map(|a| a.job.invocation().turn_id.as_str()),
        )?)
    }

    fn snapshot(&mut self, known: Option<u64>) -> Result<Reply, Error> {
        let history = if known == Some(self.history_version) {
            None
        } else {
            Some(self.history(HistoryBlock::Tail)?)
        };
        let run = self.active.as_ref();
        let steering = run.and_then(|r| r.job.steering());
        let summary = |s: &str| {
            s.lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(92)
                .collect::<String>()
        };
        Ok(Reply::State(Box::new(Snapshot {
            revision: self.revision,
            workflow: self.workflow.clone(),
            session: self.session.clone(),
            phase: self.phase,
            turn: self.turn.clone(),
            elapsed_ms: run
                .map(|r| r.started.elapsed().as_millis() as u64)
                .or(self.elapsed),
            submission: run.map(|r| history::clipped(r.prompt.clone())),
            preview: run.map_or_else(|| self.stopped_preview.clone(), |r| r.preview.blocks()),
            retained_footer: self
                .retained
                .as_ref()
                .and_then(|pending| history::turn_footer(&pending.completion.result.usages)),
            detail: self.detail.clone(),
            can_steer: self.phase == Phase::Running && steering.is_some(),
            followups: self
                .followups
                .iter()
                .map(|next| summary(&next.text))
                .collect(),
            steering: steering
                .map(|inbox| {
                    inbox
                        .pending()
                        .iter()
                        .map(|(_, text)| summary(text))
                        .collect()
                })
                .unwrap_or_default(),
            returned: self.returned.front().cloned(),
            history_version: self.history_version,
            history,
        })))
    }
}

fn stored_elapsed(turn: &mf_chat::Turn) -> Option<u64> {
    turn.finished_at?
        .checked_sub(turn.created_at)?
        .try_into()
        .ok()
}

fn validate_input(text: &str) -> Result<(), Error> {
    ensure!(
        !text.trim().is_empty() && text.len() <= MAX_INPUT_BYTES,
        InvalidSnafu {
            reason: "Enter nonblank text of at most 256 KiB."
        }
    );
    Ok(())
}
