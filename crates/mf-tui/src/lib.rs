//! CLI-only home for workflow telemetry reception and terminal presentation.
//!
//! Protocol types live in `mf-telemetry`. Runtime and compiler crates must not
//! depend on this package. Reception, state reduction, and rendering are added
//! separately from the observation contract.

#[cfg(unix)]
pub mod chat;
#[cfg(unix)]
mod clipboard;
mod duration;
pub mod graph;
#[cfg(unix)]
mod images;
#[cfg(unix)]
mod input;
pub mod logs;
#[cfg(unix)]
pub mod manifest;
#[cfg(unix)]
mod markdown;
mod performance;
pub mod receiver;
#[cfg(unix)]
pub mod remote;
#[cfg(unix)]
pub mod run;
#[cfg(unix)]
pub mod runner;
#[cfg(unix)]
pub mod runner_flow;
#[cfg(unix)]
mod selection;
pub mod state;
pub mod traces;

pub mod snapshots;
pub use snapshots::{HistorySnapshot, SnapshotMetadata, SpanData};

#[cfg(all(test, unix))]
#[path = "../tests/common/mod.rs"]
mod test_support;
