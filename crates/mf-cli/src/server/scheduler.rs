//! Event-driven background scheduler and persistence for workflow and chat schedules.

use crate::server::{
    chat_hub::ChatHubError,
    multi_flow_hub::{
        MultiFlowHub, MultiFlowHubError, PersistenceIoSnafu, PersistenceJsonSnafu,
        ScheduleExprSnafu, ScheduleNotFoundSnafu, write_private_atomic,
    },
    observation::unix_ms,
    schedule_expr::{EvalOptions, ScheduleExpr, ScheduleSpec, ScheduleWindow},
    workflow_hub::WorkflowHubError,
};
use jiff::Timestamp;
use mf_protocol::{
    GlobalEvent,
    chat::{CreateSessionRequest, SubmitTurnReply, SubmitTurnRequest},
    flows::FlowKind,
    schedules::{
        CreateScheduleRequest, DeleteScheduleReply, ScheduleDispatchStatus, ScheduleInfo,
        ScheduleListReply, ScheduleState, ScheduleTarget, UpdateScheduleRequest,
    },
    workflow::StartRunRequest,
};
use serde::{Deserialize, Serialize};
use snafu::{OptionExt, ResultExt, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, Weak},
    thread::{self, JoinHandle},
    time::Duration,
};
use uuid::Uuid;

const PERSISTENCE_VERSION: u32 = 1;
const MAX_IDLE_WAIT: Duration = Duration::from_secs(60);
const INITIAL_BUSY_BACKOFF_MS: i64 = 250;
const MAX_BUSY_BACKOFF_MS: i64 = 5_000;
/// Grace margin past `window_end_ms` so normal OS timer wakeup jitter does not
/// falsely mark an exact schedule (`start == end`) or boundary-sampled fire as missed.
const WAKEUP_GRACE_MS: i64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedWindow {
    start_ms: i64,
    anchor_ms: i64,
    end_ms: i64,
}

impl PersistedWindow {
    fn from_window(window: ScheduleWindow) -> Self {
        Self {
            start_ms: window.start.as_millisecond(),
            anchor_ms: window.anchor.as_millisecond(),
            end_ms: window.end.as_millisecond(),
        }
    }

    fn to_window(self) -> Option<ScheduleWindow> {
        Some(ScheduleWindow {
            start: Timestamp::from_millisecond(self.start_ms).ok()?,
            anchor: Timestamp::from_millisecond(self.anchor_ms).ok()?,
            end: Timestamp::from_millisecond(self.end_ms).ok()?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ScheduleRecord {
    info: ScheduleInfo,
    #[serde(default)]
    revision: u64,
    /// Absolute firing window frozen at creation/update for relative `@in` schedules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed_one_shot_window: Option<PersistedWindow>,
    #[serde(skip)]
    busy_attempts: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedSchedules {
    version: u32,
    schedules: Vec<ScheduleRecord>,
}

struct SchedulerState {
    closed: bool,
    schedules: BTreeMap<String, ScheduleRecord>,
}

struct DueDispatch {
    id: String,
    revision: u64,
    flow: String,
    name: Option<String>,
    target: ScheduleTarget,
    window_end_ms: i64,
}

enum DispatchOutcome {
    DispatchedWorkflow {
        run_id: String,
        fired_at_ms: i64,
    },
    DispatchedChat {
        session_id: String,
        turn_id: Option<String>,
        queued: bool,
        fired_at_ms: i64,
    },
    Busy {
        message: String,
        now_ms: i64,
    },
    Failed {
        message: String,
        now_ms: i64,
    },
}

/// Coordinates scheduled tasks, atomic persistence, and the background wakeup thread.
pub struct ScheduleHub {
    persist_path: Option<PathBuf>,
    state: Mutex<SchedulerState>,
    wakeup: Condvar,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ScheduleHub {
    /// Open the schedule hub, restoring and reconciling persisted schedules if present.
    pub fn open(persist_path: Option<PathBuf>) -> Result<Arc<Self>, MultiFlowHubError> {
        let mut schedules = BTreeMap::new();
        let mut reconciled = false;

        if let Some(path) = persist_path.as_deref()
            && path.exists()
        {
            let raw = fs::read_to_string(path).context(PersistenceIoSnafu {
                path: path.to_path_buf(),
            })?;
            let persisted: PersistedSchedules =
                serde_json::from_str(&raw).context(PersistenceJsonSnafu {
                    path: path.to_path_buf(),
                })?;
            let now_ms = unix_ms();
            for mut record in persisted.schedules {
                if reconcile_on_startup(&mut record, now_ms) {
                    reconciled = true;
                }
                schedules.insert(record.info.id.clone(), record);
            }
        }

        let hub = Arc::new(Self {
            persist_path,
            state: Mutex::new(SchedulerState {
                closed: false,
                schedules,
            }),
            wakeup: Condvar::new(),
            worker: Mutex::new(None),
        });

        if reconciled {
            hub.persist_locked_snapshot()?;
        }

        Ok(hub)
    }

    /// Start the background scheduler thread holding a weak reference to the owning `MultiFlowHub`.
    pub fn start_worker(self: &Arc<Self>, owner: Weak<MultiFlowHub>) {
        let mut slot = self.worker.lock().expect("scheduler worker lock");
        if slot.is_some() {
            return;
        }
        let hub = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("mf-scheduler".into())
            .spawn(move || hub.run_loop(owner))
            .expect("spawn scheduler thread");
        *slot = Some(handle);
    }

    /// Stop the scheduler thread cleanly.
    pub fn shutdown(&self) {
        {
            let mut state = self.state.lock().expect("scheduler state lock");
            state.closed = true;
            self.wakeup.notify_all();
        }
        if let Some(handle) = self.worker.lock().expect("scheduler worker lock").take() {
            let _ = handle.join();
        }
    }

    /// Create and optionally activate a new schedule for a resolved target flow.
    pub fn create(
        &self,
        flow: String,
        flow_kind: FlowKind,
        request: CreateScheduleRequest,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        let now_ms = unix_ms();
        let now_ts = timestamp_from_ms(now_ms);
        let id = format!("sched-{}", Uuid::new_v4().simple());
        let target = build_create_target(flow_kind, &request)?;
        let name = normalize_optional_text(request.name);
        let timezone = normalize_optional_text(request.timezone);
        let parsed = ScheduleExpr::parse(&request.expr).context(ScheduleExprSnafu)?;

        let eval_opts = EvalOptions {
            timezone: timezone.as_deref(),
            hash_seed: Some(&id),
        };
        let initial_window = parsed
            .next_window(now_ts, &eval_opts)
            .context(ScheduleExprSnafu)?;

        let fixed_one_shot_window = match parsed.spec() {
            ScheduleSpec::In(_) => initial_window.map(PersistedWindow::from_window),
            _ => None,
        };

        let (state_enum, next_window_start_ms, next_window_end_ms, planned_fire_at_ms) =
            if !request.enabled {
                (ScheduleState::Paused, None, None, None)
            } else if let Some(win) = initial_window {
                let effective = win.remaining_from(now_ts).unwrap_or(win);
                let planned = pick_fire_ms(&parsed, effective, &id);
                (
                    ScheduleState::Active,
                    Some(win.start.as_millisecond()),
                    Some(win.end.as_millisecond()),
                    Some(planned),
                )
            } else {
                (ScheduleState::Expired, None, None, None)
            };

        let info = ScheduleInfo {
            id: id.clone(),
            name,
            flow,
            expr: parsed.raw().to_owned(),
            timezone,
            enabled: request.enabled,
            state: state_enum,
            target,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            next_window_start_ms,
            next_window_end_ms,
            planned_fire_at_ms,
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };

        let record = ScheduleRecord {
            info: info.clone(),
            revision: 1,
            fixed_one_shot_window,
            busy_attempts: 0,
        };

        let snapshot = {
            let mut state = self.state.lock().expect("scheduler state lock");
            ensure!(!state.closed, crate::server::multi_flow_hub::ClosedSnafu);
            state.schedules.insert(id, record);
            self.wakeup.notify_all();
            snapshot_records(&state.schedules)
        };
        self.persist_records(&snapshot)?;
        Ok(info)
    }

    /// List schedules with optional flow and `enabled` filters.
    pub fn list(
        &self,
        flow_filter: Option<&str>,
        enabled_filter: Option<bool>,
    ) -> ScheduleListReply {
        let state = self.state.lock().expect("scheduler state lock");
        let mut schedules: Vec<ScheduleInfo> = state
            .schedules
            .values()
            .filter(|rec| flow_filter.is_none_or(|f| rec.info.flow == f))
            .filter(|rec| enabled_filter.is_none_or(|en| rec.info.enabled == en))
            .map(|rec| rec.info.clone())
            .collect();
        schedules.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        ScheduleListReply {
            server_time_ms: unix_ms(),
            schedules,
        }
    }

    /// Fetch a single schedule by ID (optionally enforcing owning flow scope).
    pub fn get(
        &self,
        id: &str,
        flow_filter: Option<&str>,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        let state = self.state.lock().expect("scheduler state lock");
        let rec = state
            .schedules
            .get(id)
            .filter(|rec| flow_filter.is_none_or(|f| rec.info.flow == f))
            .with_context(|| ScheduleNotFoundSnafu {
                schedule_id: id.to_owned(),
            })?;
        Ok(rec.info.clone())
    }

    /// Patch a schedule's configuration, payload, or `enabled` pause/resume state.
    pub fn update(
        &self,
        id: &str,
        flow_filter: Option<&str>,
        request: UpdateScheduleRequest,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        let now_ms = unix_ms();
        let now_ts = timestamp_from_ms(now_ms);

        let (updated_info, snapshot) = {
            let mut state = self.state.lock().expect("scheduler state lock");
            ensure!(!state.closed, crate::server::multi_flow_hub::ClosedSnafu);

            let current = state
                .schedules
                .get(id)
                .filter(|rec| flow_filter.is_none_or(|f| rec.info.flow == f))
                .cloned()
                .with_context(|| ScheduleNotFoundSnafu {
                    schedule_id: id.to_owned(),
                })?;

            let mut next = current.clone();
            // Update target payload while enforcing target kind invariants.
            apply_target_update(&mut next.info.target, &request)?;

            if let Some(raw_name) = request.name {
                next.info.name = normalize_optional_text(Some(raw_name));
            }

            let expr_changed = request.expr.is_some();
            if let Some(raw_expr) = request.expr {
                next.info.expr = raw_expr;
            }
            let tz_changed = request.timezone.is_some();
            if let Some(raw_tz) = request.timezone {
                next.info.timezone = normalize_optional_text(Some(raw_tz));
            }

            // Always validate the resulting expression + timezone combination.
            let parsed = ScheduleExpr::parse(&next.info.expr).context(ScheduleExprSnafu)?;
            next.info.expr = parsed.raw().to_owned();
            let eval_opts = EvalOptions {
                timezone: next.info.timezone.as_deref(),
                hash_seed: Some(&next.info.id),
            };
            // Validate timezone compatibility and hash seed eagerly.
            let fresh_window = parsed
                .next_window(now_ts, &eval_opts)
                .context(ScheduleExprSnafu)?;

            if expr_changed {
                next.fixed_one_shot_window = match parsed.spec() {
                    ScheduleSpec::In(_) => fresh_window.map(PersistedWindow::from_window),
                    _ => None,
                };
            }

            let enabling_transition = request.enabled == Some(true) && !current.info.enabled;
            let disabling_transition = request.enabled == Some(false);

            if let Some(en) = request.enabled {
                if en && !expr_changed && current.info.state == ScheduleState::Completed {
                    return crate::server::multi_flow_hub::InvalidRequestSnafu {
                        reason: "completed one-shot schedule cannot be re-enabled without updating `expr`"
                            .to_owned(),
                    }
                    .fail();
                }
                next.info.enabled = en;
            }

            let needs_recompute =
                expr_changed || tz_changed || enabling_transition || disabling_transition;

            if needs_recompute {
                next.busy_attempts = 0;
                if !next.info.enabled {
                    next.info.state = if !expr_changed
                        && matches!(
                            current.info.state,
                            ScheduleState::Completed | ScheduleState::Expired
                        ) {
                        current.info.state
                    } else {
                        ScheduleState::Paused
                    };
                    next.info.next_window_start_ms = None;
                    next.info.next_window_end_ms = None;
                    next.info.planned_fire_at_ms = None;
                } else {
                    let window = if matches!(parsed.spec(), ScheduleSpec::In(_)) && !expr_changed {
                        next.fixed_one_shot_window
                            .and_then(PersistedWindow::to_window)
                            .filter(|w| w.end > now_ts)
                    } else {
                        fresh_window
                    };
                    if let Some(win) = window {
                        let effective = win.remaining_from(now_ts).unwrap_or(win);
                        let planned = pick_fire_ms(&parsed, effective, &next.info.id);
                        next.info.state = ScheduleState::Active;
                        next.info.next_window_start_ms = Some(win.start.as_millisecond());
                        next.info.next_window_end_ms = Some(win.end.as_millisecond());
                        next.info.planned_fire_at_ms = Some(planned);
                    } else {
                        next.info.state = ScheduleState::Expired;
                        next.info.next_window_start_ms = None;
                        next.info.next_window_end_ms = None;
                        next.info.planned_fire_at_ms = None;
                    }
                }
            }

            next.info.updated_at_ms = now_ms;
            next.revision = next.revision.saturating_add(1);
            let info = next.info.clone();
            state.schedules.insert(id.to_owned(), next);
            self.wakeup.notify_all();
            (info, snapshot_records(&state.schedules))
        };

        self.persist_records(&snapshot)?;
        Ok(updated_info)
    }

    /// Delete a schedule by ID (optionally enforcing owning flow scope).
    pub fn delete(
        &self,
        id: &str,
        flow_filter: Option<&str>,
    ) -> Result<DeleteScheduleReply, MultiFlowHubError> {
        self.delete_returning_flow(id, flow_filter)
            .map(|(reply, _)| reply)
    }

    pub(crate) fn delete_returning_flow(
        &self,
        id: &str,
        flow_filter: Option<&str>,
    ) -> Result<(DeleteScheduleReply, String), MultiFlowHubError> {
        let (flow, snapshot) = {
            let mut state = self.state.lock().expect("scheduler state lock");
            ensure!(!state.closed, crate::server::multi_flow_hub::ClosedSnafu);
            let matches_flow = state
                .schedules
                .get(id)
                .is_some_and(|rec| flow_filter.is_none_or(|f| rec.info.flow == f));
            ensure!(
                matches_flow,
                ScheduleNotFoundSnafu {
                    schedule_id: id.to_owned(),
                }
            );
            let removed = state.schedules.remove(id).expect("checked schedule exists");
            self.wakeup.notify_all();
            (removed.info.flow, snapshot_records(&state.schedules))
        };
        self.persist_records(&snapshot)?;
        Ok((
            DeleteScheduleReply {
                id: id.to_owned(),
                removed: true,
            },
            flow,
        ))
    }

    fn run_loop(&self, owner: Weak<MultiFlowHub>) {
        loop {
            let due_or_wait = {
                let mut state = self.state.lock().expect("scheduler state lock");
                if state.closed {
                    break;
                }
                let now_ms = unix_ms();

                // First handle any active schedules whose window already expired past grace.
                let mut expired_updates = Vec::new();
                for rec in state.schedules.values_mut() {
                    if rec.info.state == ScheduleState::Active
                        && rec.info.enabled
                        && let Some(end_ms) = rec.info.next_window_end_ms
                        && now_ms > end_ms.saturating_add(WAKEUP_GRACE_MS)
                    {
                        rec.info.last_status = Some(ScheduleDispatchStatus::MissedWindow);
                        rec.info.last_error = Some("firing window expired before dispatch".into());
                        rec.info.updated_at_ms = now_ms;
                        rec.busy_attempts = 0;
                        advance_after_window(rec, now_ms);
                        expired_updates.push(rec.info.clone());
                    }
                }
                if !expired_updates.is_empty() {
                    let snapshot = snapshot_records(&state.schedules);
                    drop(state);
                    let _ = self.persist_records(&snapshot);
                    if let Some(hub) = owner.upgrade() {
                        for info in expired_updates {
                            hub.emit_global(GlobalEvent::ScheduleUpdated {
                                schedule: Box::new(info),
                            });
                        }
                    }
                    continue;
                }

                // Pick the earliest due schedule.
                let due = state
                    .schedules
                    .values()
                    .filter(|rec| rec.info.state == ScheduleState::Active && rec.info.enabled)
                    .filter_map(|rec| {
                        let planned = rec.info.planned_fire_at_ms?;
                        let end = rec.info.next_window_end_ms?;
                        (planned <= now_ms).then_some((planned, rec, end))
                    })
                    .min_by_key(|(planned, _, _)| *planned)
                    .map(|(_, rec, window_end_ms)| DueDispatch {
                        id: rec.info.id.clone(),
                        revision: rec.revision,
                        flow: rec.info.flow.clone(),
                        name: rec.info.name.clone(),
                        target: rec.info.target.clone(),
                        window_end_ms,
                    });

                if let Some(due) = due {
                    Ok(due)
                } else {
                    let next_fire_ms = state
                        .schedules
                        .values()
                        .filter(|rec| rec.info.state == ScheduleState::Active && rec.info.enabled)
                        .filter_map(|rec| rec.info.planned_fire_at_ms)
                        .min();
                    match next_fire_ms {
                        Some(target_ms) => {
                            let wait_ms = (target_ms - now_ms).max(1) as u64;
                            let dur = Duration::from_millis(wait_ms).min(MAX_IDLE_WAIT);
                            drop(
                                self.wakeup
                                    .wait_timeout(state, dur)
                                    .expect("scheduler condvar wait"),
                            );
                        }
                        None => {
                            drop(self.wakeup.wait(state).expect("scheduler condvar wait"));
                        }
                    }
                    Err(())
                }
            };

            let Ok(due) = due_or_wait else {
                continue;
            };

            let Some(hub) = owner.upgrade() else {
                break;
            };
            let outcome = dispatch_target(&hub, &due);

            let updated = {
                let mut state = self.state.lock().expect("scheduler state lock");
                if state.closed {
                    break;
                }
                let mut updated_info = None;
                if let Some(rec) = state.schedules.get_mut(&due.id)
                    && rec.revision == due.revision
                    && rec.info.state == ScheduleState::Active
                    && rec.info.enabled
                {
                    apply_dispatch_outcome(rec, due.window_end_ms, outcome);
                    updated_info = Some(rec.info.clone());
                }
                updated_info.map(|info| (info, snapshot_records(&state.schedules)))
            };
            if let Some((info, snapshot)) = updated {
                let _ = self.persist_records(&snapshot);
                hub.emit_global(GlobalEvent::ScheduleUpdated {
                    schedule: Box::new(info),
                });
            }
        }
    }

    fn persist_locked_snapshot(&self) -> Result<(), MultiFlowHubError> {
        let snapshot = {
            let state = self.state.lock().expect("scheduler state lock");
            snapshot_records(&state.schedules)
        };
        self.persist_records(&snapshot)
    }

    fn persist_records(&self, records: &[ScheduleRecord]) -> Result<(), MultiFlowHubError> {
        let Some(path) = self.persist_path.as_deref() else {
            return Ok(());
        };
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let payload = PersistedSchedules {
            version: PERSISTENCE_VERSION,
            schedules: records.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&payload).context(PersistenceJsonSnafu {
            path: path.to_path_buf(),
        })?;
        write_private_atomic(dir, path, &bytes)
    }
}

fn dispatch_target(hub: &MultiFlowHub, due: &DueDispatch) -> DispatchOutcome {
    let now_ms = unix_ms();
    match &due.target {
        ScheduleTarget::Workflow { inputs } => match hub.workflow_hub(&due.flow) {
            Ok(wf_hub) => match wf_hub.start_run(
                StartRunRequest {
                    flow: None,
                    inputs: inputs.clone(),
                },
                false,
            ) {
                Ok(run) => DispatchOutcome::DispatchedWorkflow {
                    run_id: run.run_id,
                    fired_at_ms: now_ms,
                },
                Err(WorkflowHubError::Capacity { limit }) => DispatchOutcome::Busy {
                    message: format!("maximum concurrent runs ({limit}) reached"),
                    now_ms,
                },
                Err(err) => DispatchOutcome::Failed {
                    message: err.to_string(),
                    now_ms,
                },
            },
            Err(err) => DispatchOutcome::Failed {
                message: err.to_string(),
                now_ms,
            },
        },
        ScheduleTarget::Chat {
            prompt,
            session_id,
            queue_if_busy,
        } => match hub.chat_hub(&due.flow) {
            Ok(chat_hub) => {
                let resolved_session = match session_id {
                    Some(sid) => sid.clone(),
                    None => match chat_hub.create_session(CreateSessionRequest {
                        title: due.name.clone(),
                        prompt_title: due.name.is_none().then(|| prompt.clone()),
                        max_title_chars: None,
                        system: None,
                    }) {
                        Ok(info) => info.id,
                        Err(err) => {
                            return DispatchOutcome::Failed {
                                message: err.to_string(),
                                now_ms,
                            };
                        }
                    },
                };
                match chat_hub.submit_turn(
                    &resolved_session,
                    SubmitTurnRequest {
                        prompt: prompt.clone(),
                        expected_revision: None,
                        queue_if_busy: *queue_if_busy,
                        client_id: None,
                    },
                ) {
                    Ok(SubmitTurnReply::Started { invocation, .. }) => {
                        DispatchOutcome::DispatchedChat {
                            session_id: invocation.session_id,
                            turn_id: Some(invocation.turn_id),
                            queued: false,
                            fired_at_ms: now_ms,
                        }
                    }
                    Ok(SubmitTurnReply::Queued { snapshot, .. }) => {
                        DispatchOutcome::DispatchedChat {
                            session_id: snapshot.session.id,
                            turn_id: None,
                            queued: true,
                            fired_at_ms: now_ms,
                        }
                    }
                    Err(ChatHubError::Busy | ChatHubError::Capacity { .. }) => {
                        DispatchOutcome::Busy {
                            message: "chat session or flow is currently busy".to_owned(),
                            now_ms,
                        }
                    }
                    Err(err) => DispatchOutcome::Failed {
                        message: err.to_string(),
                        now_ms,
                    },
                }
            }
            Err(err) => DispatchOutcome::Failed {
                message: err.to_string(),
                now_ms,
            },
        },
    }
}

fn apply_dispatch_outcome(rec: &mut ScheduleRecord, window_end_ms: i64, outcome: DispatchOutcome) {
    match outcome {
        DispatchOutcome::DispatchedWorkflow {
            run_id,
            fired_at_ms,
        } => {
            rec.busy_attempts = 0;
            rec.info.last_fire_at_ms = Some(fired_at_ms);
            rec.info.last_run_id = Some(run_id);
            rec.info.last_session_id = None;
            rec.info.last_turn_id = None;
            rec.info.last_status = Some(ScheduleDispatchStatus::Dispatched);
            rec.info.last_error = None;
            rec.info.run_count = rec.info.run_count.saturating_add(1);
            rec.info.updated_at_ms = fired_at_ms;
            advance_after_dispatch(rec, fired_at_ms);
        }
        DispatchOutcome::DispatchedChat {
            session_id,
            turn_id,
            queued,
            fired_at_ms,
        } => {
            rec.busy_attempts = 0;
            rec.info.last_fire_at_ms = Some(fired_at_ms);
            rec.info.last_run_id = None;
            rec.info.last_session_id = Some(session_id);
            rec.info.last_turn_id = turn_id;
            rec.info.last_status = Some(if queued {
                ScheduleDispatchStatus::Queued
            } else {
                ScheduleDispatchStatus::Dispatched
            });
            rec.info.last_error = None;
            rec.info.run_count = rec.info.run_count.saturating_add(1);
            rec.info.updated_at_ms = fired_at_ms;
            advance_after_dispatch(rec, fired_at_ms);
        }
        DispatchOutcome::Busy { message, now_ms } => {
            // Defer within remaining firing window using bounded exponential backoff.
            let shift = rec.busy_attempts.min(5);
            let backoff_ms = (INITIAL_BUSY_BACKOFF_MS << shift).min(MAX_BUSY_BACKOFF_MS);
            let retry_at = now_ms.saturating_add(backoff_ms);
            if retry_at <= window_end_ms {
                rec.busy_attempts = rec.busy_attempts.saturating_add(1);
                rec.info.planned_fire_at_ms = Some(retry_at);
                rec.info.updated_at_ms = now_ms;
            } else {
                rec.busy_attempts = 0;
                rec.info.last_status = Some(ScheduleDispatchStatus::SkippedBusy);
                rec.info.last_error = Some(message);
                rec.info.updated_at_ms = now_ms;
                advance_after_window(rec, now_ms);
            }
        }
        DispatchOutcome::Failed { message, now_ms } => {
            rec.busy_attempts = 0;
            rec.info.last_status = Some(ScheduleDispatchStatus::DispatchFailed);
            rec.info.last_error = Some(message);
            rec.info.updated_at_ms = now_ms;
            advance_after_window(rec, now_ms);
        }
    }
}

fn expire_schedule_window(rec: &mut ScheduleRecord) {
    rec.info.state = ScheduleState::Expired;
    rec.info.next_window_start_ms = None;
    rec.info.next_window_end_ms = None;
    rec.info.planned_fire_at_ms = None;
}

fn advance_after_dispatch(rec: &mut ScheduleRecord, fired_at_ms: i64) {
    let Ok(parsed) = ScheduleExpr::parse(&rec.info.expr) else {
        expire_schedule_window(rec);
        return;
    };
    if parsed.is_one_shot() {
        rec.info.state = ScheduleState::Completed;
        rec.info.next_window_start_ms = None;
        rec.info.next_window_end_ms = None;
        rec.info.planned_fire_at_ms = None;
        return;
    }
    let cursor_ms = if matches!(parsed.spec(), ScheduleSpec::Every(_)) {
        fired_at_ms
    } else {
        rec.info
            .next_window_end_ms
            .unwrap_or(fired_at_ms)
            .max(fired_at_ms)
    };
    schedule_next_from(rec, &parsed, cursor_ms, fired_at_ms);
}

fn advance_after_window(rec: &mut ScheduleRecord, now_ms: i64) {
    let Ok(parsed) = ScheduleExpr::parse(&rec.info.expr) else {
        expire_schedule_window(rec);
        return;
    };
    if parsed.is_one_shot() {
        expire_schedule_window(rec);
        return;
    }
    let cursor_ms = if matches!(parsed.spec(), ScheduleSpec::Every(_)) {
        now_ms
    } else {
        rec.info.next_window_end_ms.unwrap_or(now_ms).max(now_ms)
    };
    schedule_next_from(rec, &parsed, cursor_ms, now_ms);
}

fn schedule_next_from(
    rec: &mut ScheduleRecord,
    parsed: &ScheduleExpr,
    cursor_ms: i64,
    now_ms: i64,
) {
    let eval_opts = EvalOptions {
        timezone: rec.info.timezone.as_deref(),
        hash_seed: Some(&rec.info.id),
    };
    let cursor_ts = timestamp_from_ms(cursor_ms);
    let now_ts = timestamp_from_ms(now_ms);
    match parsed.next_window(cursor_ts, &eval_opts) {
        Ok(Some(win)) => {
            let effective = win.remaining_from(now_ts).unwrap_or(win);
            let planned = pick_fire_ms(parsed, effective, &rec.info.id);
            rec.info.state = ScheduleState::Active;
            rec.info.next_window_start_ms = Some(win.start.as_millisecond());
            rec.info.next_window_end_ms = Some(win.end.as_millisecond());
            rec.info.planned_fire_at_ms = Some(planned);
        }
        _ => expire_schedule_window(rec),
    }
}

fn reconcile_on_startup(rec: &mut ScheduleRecord, now_ms: i64) -> bool {
    if rec.info.state != ScheduleState::Active || !rec.info.enabled {
        return false;
    }
    let Some(end_ms) = rec.info.next_window_end_ms else {
        advance_after_window(rec, now_ms);
        return true;
    };
    if now_ms <= end_ms {
        // Still inside the persisted firing window; clamp planned fire time to `[now, end]`.
        if let Some(planned_ms) = rec.info.planned_fire_at_ms
            && planned_ms < now_ms
        {
            rec.info.planned_fire_at_ms = Some(now_ms.min(end_ms));
            rec.info.updated_at_ms = now_ms;
            return true;
        }
        return false;
    }
    rec.info.last_status = Some(ScheduleDispatchStatus::MissedWindow);
    rec.info.last_error = Some("firing window expired while server was stopped".into());
    rec.info.updated_at_ms = now_ms;
    advance_after_window(rec, now_ms);
    true
}

fn build_create_target(
    flow_kind: FlowKind,
    request: &CreateScheduleRequest,
) -> Result<ScheduleTarget, MultiFlowHubError> {
    match flow_kind {
        FlowKind::Workflow => {
            ensure!(
                request.prompt.is_none() && request.session_id.is_none() && !request.queue_if_busy,
                crate::server::multi_flow_hub::InvalidRequestSnafu {
                    reason:
                        "`prompt`, `session_id`, and `queue_if_busy` are only valid for chat flows"
                            .to_owned(),
                }
            );
            Ok(ScheduleTarget::Workflow {
                inputs: request.inputs.clone().unwrap_or_default(),
            })
        }
        FlowKind::Chat => {
            ensure!(
                request.inputs.is_none(),
                crate::server::multi_flow_hub::InvalidRequestSnafu {
                    reason: "`inputs` is only valid for workflow flows".to_owned(),
                }
            );
            let prompt = request
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .with_context(|| crate::server::multi_flow_hub::InvalidRequestSnafu {
                    reason: "chat flow schedules require a nonblank `prompt`".to_owned(),
                })?;
            let session_id = normalize_optional_text(request.session_id.clone());
            Ok(ScheduleTarget::Chat {
                prompt: prompt.to_owned(),
                session_id,
                queue_if_busy: request.queue_if_busy,
            })
        }
    }
}

fn apply_target_update(
    target: &mut ScheduleTarget,
    request: &UpdateScheduleRequest,
) -> Result<(), MultiFlowHubError> {
    match target {
        ScheduleTarget::Workflow { inputs } => {
            ensure!(
                request.prompt.is_none()
                    && request.session_id.is_none()
                    && request.queue_if_busy.is_none(),
                crate::server::multi_flow_hub::InvalidRequestSnafu {
                    reason:
                        "`prompt`, `session_id`, and `queue_if_busy` are only valid for chat flows"
                            .to_owned(),
                }
            );
            if let Some(new_inputs) = &request.inputs {
                *inputs = new_inputs.clone();
            }
        }
        ScheduleTarget::Chat {
            prompt,
            session_id,
            queue_if_busy,
        } => {
            ensure!(
                request.inputs.is_none(),
                crate::server::multi_flow_hub::InvalidRequestSnafu {
                    reason: "`inputs` is only valid for workflow flows".to_owned(),
                }
            );
            if let Some(new_prompt) = &request.prompt {
                let trimmed = new_prompt.trim();
                ensure!(
                    !trimmed.is_empty(),
                    crate::server::multi_flow_hub::InvalidRequestSnafu {
                        reason: "chat schedule `prompt` must not be blank".to_owned(),
                    }
                );
                *prompt = trimmed.to_owned();
            }
            if let Some(raw_sid) = &request.session_id {
                *session_id = normalize_optional_text(Some(raw_sid.clone()));
            }
            if let Some(q) = request.queue_if_busy {
                *queue_if_busy = q;
            }
        }
    }
    Ok(())
}

fn pick_fire_ms(parsed: &ScheduleExpr, window: ScheduleWindow, seed: &str) -> i64 {
    if window.is_exact() {
        return window.start.as_millisecond();
    }
    let chosen = if matches!(
        parsed.spec(),
        ScheduleSpec::Cron { cron, .. }
            if cron.fuzzy_kind() == crate::server::schedule_expr::CronFuzzyKind::DeterministicHash
    ) {
        window.pick_stable(seed, 0)
    } else {
        window.pick_with_u64(random_u64())
    };
    chosen.as_millisecond()
}

fn random_u64() -> u64 {
    let mut buf = [0u8; 8];
    if getrandom::fill(&mut buf).is_ok() {
        u64::from_le_bytes(buf)
    } else {
        unix_ms() as u64
    }
}

fn timestamp_from_ms(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap_or(Timestamp::UNIX_EPOCH)
}

fn normalize_optional_text(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn snapshot_records(map: &BTreeMap<String, ScheduleRecord>) -> Vec<ScheduleRecord> {
    map.values().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(expr: &str, state: ScheduleState, enabled: bool) -> ScheduleRecord {
        ScheduleRecord {
            info: ScheduleInfo {
                id: "sched-test".into(),
                name: Some("test".into()),
                flow: "alpha".into(),
                expr: expr.into(),
                timezone: None,
                enabled,
                state,
                target: ScheduleTarget::Workflow {
                    inputs: serde_json::Map::new(),
                },
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
                next_window_start_ms: Some(2_000),
                next_window_end_ms: Some(5_000),
                planned_fire_at_ms: Some(3_000),
                last_fire_at_ms: None,
                last_run_id: None,
                last_session_id: None,
                last_turn_id: None,
                last_status: None,
                last_error: None,
                run_count: 0,
            },
            revision: 1,
            fixed_one_shot_window: None,
            busy_attempts: 0,
        }
    }

    #[test]
    fn reconcile_on_startup_handles_paused_in_window_and_missed_windows() {
        // Paused schedules are untouched.
        let mut paused = sample_record("@every 10s", ScheduleState::Paused, false);
        assert!(!reconcile_on_startup(&mut paused, 10_000));

        // Active schedule still inside window with future planned fire is untouched.
        let mut future = sample_record("@every 10s", ScheduleState::Active, true);
        assert!(!reconcile_on_startup(&mut future, 2_500));
        assert_eq!(future.info.planned_fire_at_ms, Some(3_000));

        // Active schedule inside window whose planned time passed is clamped to `now_ms`.
        let mut clamped = sample_record("@every 10s", ScheduleState::Active, true);
        assert!(reconcile_on_startup(&mut clamped, 4_000));
        assert_eq!(clamped.info.planned_fire_at_ms, Some(4_000));

        // Active recurring schedule past window records MissedWindow and advances.
        let mut missed = sample_record("@every 10s", ScheduleState::Active, true);
        assert!(reconcile_on_startup(&mut missed, 6_000));
        assert_eq!(
            missed.info.last_status,
            Some(ScheduleDispatchStatus::MissedWindow)
        );
        assert_eq!(missed.info.state, ScheduleState::Active);
        assert!(missed.info.next_window_start_ms.unwrap() >= 16_000);

        // Active one-shot past window becomes Expired.
        let mut expired = sample_record("@in 5s", ScheduleState::Active, true);
        assert!(reconcile_on_startup(&mut expired, 6_000));
        assert_eq!(expired.info.state, ScheduleState::Expired);
        assert_eq!(expired.info.planned_fire_at_ms, None);

        // Active record missing window end recovers cleanly.
        let mut missing_end = sample_record("@every 10s", ScheduleState::Active, true);
        missing_end.info.next_window_end_ms = None;
        assert!(reconcile_on_startup(&mut missing_end, 6_000));
        assert!(missing_end.info.next_window_end_ms.is_some());
    }

    #[test]
    fn apply_dispatch_outcome_covers_dispatched_queued_busy_backoff_and_failed() {
        // Workflow dispatch on one-shot marks Completed.
        let mut one_shot = sample_record("@in 5s", ScheduleState::Active, true);
        apply_dispatch_outcome(
            &mut one_shot,
            5_000,
            DispatchOutcome::DispatchedWorkflow {
                run_id: "run-1".into(),
                fired_at_ms: 3_000,
            },
        );
        assert_eq!(one_shot.info.state, ScheduleState::Completed);
        assert_eq!(one_shot.info.last_run_id.as_deref(), Some("run-1"));
        assert_eq!(one_shot.info.run_count, 1);

        // Chat queued dispatch on recurring advances window.
        let mut chat = sample_record("@every 10s", ScheduleState::Active, true);
        apply_dispatch_outcome(
            &mut chat,
            5_000,
            DispatchOutcome::DispatchedChat {
                session_id: "sess-1".into(),
                turn_id: None,
                queued: true,
                fired_at_ms: 3_000,
            },
        );
        assert_eq!(chat.info.state, ScheduleState::Active);
        assert_eq!(chat.info.last_status, Some(ScheduleDispatchStatus::Queued));
        assert_eq!(chat.info.last_session_id.as_deref(), Some("sess-1"));

        // Busy inside window defers with exponential backoff; past window marks SkippedBusy.
        let mut busy = sample_record("@every 10s", ScheduleState::Active, true);
        apply_dispatch_outcome(
            &mut busy,
            5_000,
            DispatchOutcome::Busy {
                message: "full".into(),
                now_ms: 3_000,
            },
        );
        assert_eq!(busy.busy_attempts, 1);
        assert_eq!(busy.info.planned_fire_at_ms, Some(3_250));

        apply_dispatch_outcome(
            &mut busy,
            5_000,
            DispatchOutcome::Busy {
                message: "still full".into(),
                now_ms: 4_900,
            },
        );
        assert_eq!(busy.busy_attempts, 0);
        assert_eq!(
            busy.info.last_status,
            Some(ScheduleDispatchStatus::SkippedBusy)
        );
        assert!(busy.info.next_window_start_ms.unwrap() >= 14_900);

        // Non-retryable failure records DispatchFailed and advances.
        let mut failed = sample_record("@in 5s", ScheduleState::Active, true);
        apply_dispatch_outcome(
            &mut failed,
            5_000,
            DispatchOutcome::Failed {
                message: "flow missing".into(),
                now_ms: 3_000,
            },
        );
        assert_eq!(
            failed.info.last_status,
            Some(ScheduleDispatchStatus::DispatchFailed)
        );
        assert_eq!(failed.info.state, ScheduleState::Expired);
    }

    #[test]
    fn pick_fire_ms_handles_exact_hash_and_fuzzy_windows() {
        let exact_expr = ScheduleExpr::parse("0 9 * * *").unwrap();
        let exact_win = ScheduleWindow {
            start: Timestamp::from_millisecond(10_000).unwrap(),
            anchor: Timestamp::from_millisecond(10_000).unwrap(),
            end: Timestamp::from_millisecond(10_000).unwrap(),
        };
        assert_eq!(pick_fire_ms(&exact_expr, exact_win, "s1"), 10_000);

        let hash_expr = ScheduleExpr::parse("H 9 * * *").unwrap();
        let wide_win = ScheduleWindow {
            start: Timestamp::from_millisecond(10_000).unwrap(),
            anchor: Timestamp::from_millisecond(20_000).unwrap(),
            end: Timestamp::from_millisecond(30_000).unwrap(),
        };
        let p1 = pick_fire_ms(&hash_expr, wide_win, "seed-a");
        let p2 = pick_fire_ms(&hash_expr, wide_win, "seed-a");
        assert_eq!(p1, p2);
        assert!((10_000..=30_000).contains(&p1));

        let fuzzy_expr = ScheduleExpr::parse("@daily 09:00..11:00").unwrap();
        let p3 = pick_fire_ms(&fuzzy_expr, wide_win, "seed-a");
        assert!((10_000..=30_000).contains(&p3));
    }

    #[test]
    fn schedule_hub_update_edge_cases_sorting_and_startup_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");

        // Pre-seed a missed recurring schedule on disk so open() reconciles and persists it.
        let seeded = PersistedSchedules {
            version: PERSISTENCE_VERSION,
            schedules: vec![sample_record("@daily 09:00", ScheduleState::Active, true)],
        };
        fs::write(&path, serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();

        let hub = ScheduleHub::open(Some(path.clone())).unwrap();
        let restored = hub.get("sched-test", None).unwrap();
        assert_eq!(
            restored.last_status,
            Some(ScheduleDispatchStatus::MissedWindow)
        );
        assert_eq!(restored.state, ScheduleState::Active);

        // Create an expired one-shot `@at` and a paused `@in` schedule to cover all update paths.
        let expired_at = hub
            .create(
                "alpha".into(),
                FlowKind::Workflow,
                CreateScheduleRequest {
                    flow: None,
                    name: Some("old".into()),
                    expr: "@at 2020-01-01T00:00:00Z".into(),
                    timezone: None,
                    enabled: true,
                    inputs: None,
                    prompt: None,
                    session_id: None,
                    queue_if_busy: false,
                },
            )
            .unwrap();
        assert_eq!(expired_at.state, ScheduleState::Expired);

        // Disabling an already expired schedule preserves Expired state.
        let disabled_expired = hub
            .update(
                &expired_at.id,
                None,
                UpdateScheduleRequest {
                    enabled: Some(false),
                    name: Some("renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(disabled_expired.state, ScheduleState::Expired);
        assert_eq!(disabled_expired.name.as_deref(), Some("renamed"));

        // Updating `@in` paused schedule and resuming it uses frozen PersistedWindow.
        let paused_in = hub
            .create(
                "alpha".into(),
                FlowKind::Workflow,
                CreateScheduleRequest {
                    flow: None,
                    name: None,
                    expr: "@in 1h..2h".into(),
                    timezone: None,
                    enabled: false,
                    inputs: None,
                    prompt: None,
                    session_id: None,
                    queue_if_busy: false,
                },
            )
            .unwrap();
        let resumed_in = hub
            .update(
                &paused_in.id,
                None,
                UpdateScheduleRequest {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(resumed_in.state, ScheduleState::Active);
        assert!(resumed_in.next_window_start_ms.is_some());

        // Updating expr to a past `@at` transitions to Expired; updating timezone works cleanly.
        let re_expired = hub
            .update(
                &paused_in.id,
                None,
                UpdateScheduleRequest {
                    expr: Some("@at 2020-01-01".into()),
                    timezone: Some("Asia/Shanghai".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(re_expired.state, ScheduleState::Expired);
        assert_eq!(re_expired.timezone.as_deref(), Some("Asia/Shanghai"));

        // Re-arming with `@in` updates fixed_one_shot_window.
        let rearmed = hub
            .update(
                &paused_in.id,
                None,
                UpdateScheduleRequest {
                    expr: Some("@in 30m".into()),
                    timezone: Some(String::new()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(rearmed.state, ScheduleState::Active);
        assert_eq!(rearmed.timezone, None);

        // List sorts multiple schedules cleanly.
        let list = hub.list(None, None);
        assert_eq!(list.schedules.len(), 3);

        // Update/delete validation and not-found paths.
        assert!(
            hub.update(
                "missing-id",
                None,
                UpdateScheduleRequest {
                    enabled: Some(false),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(hub.delete("missing-id", None).is_err());
        assert!(
            hub.update(
                &paused_in.id,
                None,
                UpdateScheduleRequest {
                    prompt: Some("invalid for workflow".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );

        let chat_s = hub
            .create(
                "chat-flow".into(),
                FlowKind::Chat,
                CreateScheduleRequest {
                    flow: None,
                    name: None,
                    expr: "@daily".into(),
                    timezone: None,
                    enabled: true,
                    inputs: None,
                    prompt: Some("hello".into()),
                    session_id: None,
                    queue_if_busy: false,
                },
            )
            .unwrap();
        assert!(
            hub.update(
                &chat_s.id,
                None,
                UpdateScheduleRequest {
                    inputs: Some(serde_json::Map::new()),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            hub.update(
                &chat_s.id,
                None,
                UpdateScheduleRequest {
                    prompt: Some("   ".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );

        // Calendar advance_after_dispatch and invalid-expr fallback paths.
        let mut cal = sample_record("@daily 09:00", ScheduleState::Active, true);
        advance_after_dispatch(&mut cal, 3_000);
        assert_eq!(cal.info.state, ScheduleState::Active);

        let mut bad = sample_record("not valid", ScheduleState::Active, true);
        advance_after_dispatch(&mut bad, 3_000);
        assert_eq!(bad.info.state, ScheduleState::Expired);
        bad.info.state = ScheduleState::Active;
        advance_after_window(&mut bad, 3_000);
        assert_eq!(bad.info.state, ScheduleState::Expired);

        // Dispatch against an empty MultiFlowHub exercises missing-flow failure paths for both kinds.
        let empty_multi = MultiFlowHub::open(crate::server::multi_flow_hub::MultiFlowHubConfig {
            state_dir: None,
            ..Default::default()
        })
        .unwrap();
        let wf_fail = dispatch_target(
            &empty_multi,
            &DueDispatch {
                id: "s1".into(),
                revision: 1,
                flow: "missing-wf".into(),
                name: None,
                target: ScheduleTarget::Workflow {
                    inputs: serde_json::Map::new(),
                },
                window_end_ms: 5_000,
            },
        );
        assert!(matches!(wf_fail, DispatchOutcome::Failed { .. }));

        let chat_fail = dispatch_target(
            &empty_multi,
            &DueDispatch {
                id: "s2".into(),
                revision: 1,
                flow: "missing-chat".into(),
                name: None,
                target: ScheduleTarget::Chat {
                    prompt: "hi".into(),
                    session_id: Some("sess-x".into()),
                    queue_if_busy: false,
                },
                window_end_ms: 5_000,
            },
        );
        assert!(matches!(chat_fail, DispatchOutcome::Failed { .. }));
        empty_multi.shutdown();
    }
}
