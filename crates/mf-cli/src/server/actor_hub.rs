//! Resident Node Actor pool and supervisor for `mf serve` and hosted workflow/chat servers.

use mf_runtime::{
    ACTOR_HUB_ENV, ActorBinding, ActorError, ActorHubGrant,
    actor::client::{SpawnedActor, resolve_actor_binary},
};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

#[derive(Debug, Snafu)]
pub enum ActorHubError {
    #[snafu(transparent)]
    Actor { source: ActorError },
    #[snafu(display("could not encode ActorHub grant: {source}"))]
    Encode { source: serde_json::Error },
    #[snafu(display("actor hub is closed"))]
    Closed,
}

/// Read-only status of one resident Node Actor hosted by `ActorHub`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentActorInfo {
    pub package: String,
    pub fingerprint: String,
    pub binary_path: PathBuf,
    pub socket_path: PathBuf,
    pub kinds: Vec<String>,
    pub restarts: u32,
}

struct ManagedActor {
    package: String,
    fingerprint: String,
    binary_path: PathBuf,
    kinds: Vec<String>,
    spawned: SpawnedActor,
    restarts: u32,
}

#[derive(Default)]
struct ActorHubState {
    closed: bool,
    actors: BTreeMap<String, ManagedActor>,
}

/// Supervises long-lived Node Actor processes shared across concurrent runs and Flows.
#[derive(Default)]
pub struct ActorHub {
    state: Mutex<ActorHubState>,
}

impl std::fmt::Debug for ActorHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ActorHub")
    }
}

impl ActorHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ensures every required Actor binding has a healthy resident process and returns a grant
    /// authorizing the child Thin Runner to connect directly to those sockets.
    pub fn ensure_bindings(
        &self,
        runner_executable: &Path,
        bindings: &[ActorBinding],
    ) -> Result<Option<ActorHubGrant>, ActorHubError> {
        if bindings.is_empty() {
            return Ok(None);
        }
        let mut state = self.state.lock().expect("actor hub state lock");
        ensure!(!state.closed, ClosedSnafu);

        let mut sockets = BTreeMap::new();
        for binding in bindings {
            let needs_start = match state.actors.get(&binding.fingerprint) {
                Some(entry) => entry.spawned.connection().health().is_err(),
                None => true,
            };
            if needs_start {
                let restarts = state
                    .actors
                    .remove(&binding.fingerprint)
                    .map_or(0, |old| old.restarts.saturating_add(1));
                let binary_path = resolve_actor_binary(binding, Some(runner_executable))?;
                let spawned = SpawnedActor::spawn(&binding.package, &binary_path)?;
                spawned.connection().health()?;
                state.actors.insert(
                    binding.fingerprint.clone(),
                    ManagedActor {
                        package: binding.package.clone(),
                        fingerprint: binding.fingerprint.clone(),
                        binary_path,
                        kinds: binding.kinds.clone(),
                        spawned,
                        restarts,
                    },
                );
            }
            let entry = state
                .actors
                .get(&binding.fingerprint)
                .expect("ensured actor entry");
            sockets.insert(
                binding.fingerprint.clone(),
                entry.spawned.socket_path().to_path_buf(),
            );
        }

        Ok(Some(ActorHubGrant {
            parent: std::process::id(),
            sockets,
        }))
    }

    /// Injects `MF_ACTOR_HUB_V1` into `command` when `bindings` is non-empty, or strips any
    /// inherited grant when the workflow uses only static/inlined nodes.
    pub fn prepare_command(
        &self,
        command: &mut Command,
        runner_executable: &Path,
        bindings: &[ActorBinding],
    ) -> Result<(), ActorHubError> {
        command.env_remove(ACTOR_HUB_ENV);
        if let Some(grant) = self.ensure_bindings(runner_executable, bindings)? {
            let encoded = serde_json::to_string(&grant).context(EncodeSnafu)?;
            command.env(ACTOR_HUB_ENV, encoded);
        }
        Ok(())
    }

    /// Returns a snapshot of all currently resident Node Actors.
    pub fn list_actors(&self) -> Vec<ResidentActorInfo> {
        let state = self.state.lock().expect("actor hub state lock");
        state
            .actors
            .values()
            .map(|entry| ResidentActorInfo {
                package: entry.package.clone(),
                fingerprint: entry.fingerprint.clone(),
                binary_path: entry.binary_path.clone(),
                socket_path: entry.spawned.socket_path().to_path_buf(),
                kinds: entry.kinds.clone(),
                restarts: entry.restarts,
            })
            .collect()
    }

    /// Gracefully shuts down all resident Node Actor processes.
    pub fn shutdown(&self) {
        let drained = {
            let mut state = self.state.lock().expect("actor hub state lock");
            state.closed = true;
            std::mem::take(&mut state.actors)
        };
        for (_, actor) in drained {
            actor.spawned.shutdown();
        }
    }
}

impl Drop for ActorHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}
