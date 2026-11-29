//! Session data: the post-compaction transcript summary and the teardown (`archive`) target and
//! outcome.
//!
//! Moved from `fl_core::vendor_adapter` (#635), which re-exports them.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::identity::AdapterIdentityBinding;

/// Post-compaction transcript inspection summary for `--resume` eligibility and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PostCompactionContext {
    pub turn_count: usize,
    pub latest_model: Option<String>,
    pub active_context_tokens: Option<u64>,
    pub post_compact_conversational_bytes: u64,
    pub bridge_session_id: Option<String>,
}

impl PostCompactionContext {
    /// Returns `true` when the transcript contains a persisted Remote Control `bridgeSessionId`.
    pub fn has_persisted_bridge_session(&self) -> bool {
        self.bridge_session_id.is_some()
    }
}

/// Target descriptor for the `archive` teardown operation.
///
/// Teardown is scoped strictly to the owned `binding` and `vendor_session_id`
/// (never cwd-wide).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeardownTarget {
    pub binding: AdapterIdentityBinding,
    pub vendor_session_id: Option<String>,
    pub control_endpoint: Option<String>,
    pub home_dir: Option<PathBuf>,
}

/// Idempotent outcome of a teardown operation (`archive`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TeardownOutcome {
    Completed,
    AlreadyAbsent,
    Unsupported { reason: String },
}
