//! Shared wire contract for miniflow workflow and chat servers.
//!
//! This crate is pure Serde and compiles on `wasm32-unknown-unknown` so native CLI
//! servers, terminal clients, and browser surfaces speak one protocol.

pub mod chat;
pub mod common;
pub mod flows;
pub mod schedules;
pub mod workflow;

pub use common::*;
