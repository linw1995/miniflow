//! Shared wire contract for miniflow workflow and chat servers.
//!
//! This crate is pure Serde and compiles on `wasm32-unknown-unknown` so native CLI
//! servers, terminal clients, and browser surfaces speak one protocol.

pub mod chat;
pub mod common;
pub mod workflow;

pub use common::*;

/// Wire protocol version negotiated during handshake.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum UTF-8 prompt or steering payload accepted over the wire.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;

/// Maximum binary observation frame payload size (matches OTLP receiver cap).
pub const MAX_OBSERVATION_FRAME_BYTES: usize = 8 * 1024 * 1024;
