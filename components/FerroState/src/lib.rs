//! FerroState: scoped agent and project memory, handoff snapshots, git session
//! checkpoints, weighted BM25 recall, and a structural code index with a
//! token-gain ledger.
//!
//! The domain types and algorithms live in `fl-core` ([`state`], [`ferrostate`],
//! [`code_index`]) and the durable backend lives in `fl-store` ([`RedbStore`]).
//! This crate is the standalone entry point to them. It re-exports that surface
//! under one name and adds the two pieces that were buried in the FerroLoop CLI
//! and Hub:
//!
//! * [`recall`]: ranked search over a store, with the surface limits used by the
//!   CLI, MCP and Hub.
//! * [`redact`]: redaction of sensitive entries and search hits for readers who
//!   are not the owner.

pub mod recall;
pub mod redact;

pub use fl_core::at::At;
pub use fl_core::store::{StateStore, StoreError};
pub use fl_core::{code_index, ferrostate, state};
pub use fl_store::RedbStore;
