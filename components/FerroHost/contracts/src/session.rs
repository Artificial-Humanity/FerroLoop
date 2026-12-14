//! The `Session` contract and its data: the post-compaction transcript summary and the teardown
//! (`archive`) target and outcome.
//!
//! The data types moved from `fl_core::vendor_adapter` (#635), which re-exports them.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::adapter::Adapter;
use crate::error::VendorAdapterError;
use crate::identity::AdapterIdentityBinding;

/// Readiness and turn-state classification of a hosted vendor session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AdapterReadiness {
    #[default]
    Unknown,
    Starting,
    ReadyIdle,
    Busy,
    Exiting,
    Exited,
}

/// Three-valued delivery outcome distinguishing definite acceptance, definite pre-write
/// refusal, and post-write ambiguity (`OutcomeUnknown`).
///
/// When `OutcomeUnknown` is returned, bytes may already have reached the vendor server or TUI;
/// callers MUST NOT automatically retry or re-enqueue the same turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TurnDeliveryOutcome {
    Accepted { turn_id: Option<String> },
    Rejected { reason: String },
    OutcomeUnknown { stage: String, message: String },
}

impl TurnDeliveryOutcome {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }

    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }

    pub fn is_outcome_unknown(&self) -> bool {
        matches!(self, Self::OutcomeUnknown { .. })
    }
}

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

/// The `Session` contract: transcript lookup, repair and inspection, and session teardown.
///
/// Both FerroLoop launch tiers implement it (#635); the Hub asks the host tier first. Every
/// method has an `Unsupported` default, so an adapter implements only what its vendor supports.
pub trait Session: Adapter {
    /// Locate the active session transcript file for `vendor_session_id` under `home_dir`
    /// (excluding archived transcripts; never scanning by newest `mtime`).
    fn find_active_session_transcript_path(
        &self,
        _home_dir: &Path,
        _vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "find_active_session_transcript_path".to_string(),
            reason: format!(
                "vendor `{}` does not support active session transcript lookup",
                self.vendor_id()
            ),
        })
    }

    /// Inspect the final non-empty line of a session transcript file and truncate any torn
    /// trailing write back to the last complete valid record (`0` when already valid or empty).
    fn repair_session_transcript_tail(
        &self,
        _transcript_path: &Path,
    ) -> Result<usize, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "repair_session_transcript_tail".to_string(),
            reason: format!(
                "vendor `{}` does not support session transcript tail repair",
                self.vendor_id()
            ),
        })
    }

    /// Estimate post-compaction active context tokens, conversational byte volume, latest
    /// model ID, normalized turn count, and persisted bridge session identity from a transcript.
    fn estimate_post_compaction_context(
        &self,
        _transcript_path: &Path,
    ) -> Result<PostCompactionContext, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "estimate_post_compaction_context".to_string(),
            reason: format!(
                "vendor `{}` does not support post-compaction context estimation",
                self.vendor_id()
            ),
        })
    }

    /// Archive the vendor session identified by `target.vendor_session_id` using the vendor's
    /// native control protocol (for example `thread/archive` on Codex).
    fn archive(&self, _target: &TeardownTarget) -> Result<TeardownOutcome, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "archive".to_string(),
            reason: format!(
                "vendor `{}` does not support session archive",
                self.vendor_id()
            ),
        })
    }
}
