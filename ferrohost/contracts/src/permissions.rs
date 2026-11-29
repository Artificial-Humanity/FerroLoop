//! Permission data that a launch carries: the posture axis and how a vendor fulfills
//! [`Posture::Auto`].
//!
//! Moved from `fl_core::permissions` (#635), which re-exports both types. The permission
//! policy and its compiler stay in `fl-core`.

use serde::{Deserialize, Serialize};

/// How a vendor resolves "ask": a separate axis from rules and sandbox.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Posture {
    /// Prompt for what no rule decides.
    Ask,
    /// Edits are accepted without a prompt; everything else follows the rules.
    AcceptEdits,
    /// The vendor's automatic approval path.
    #[default]
    Auto,
    /// Read-only planning.
    Plan,
    /// Checks disabled. Never produced by rules.
    Bypass,
}

impl Posture {
    /// Wire and CLI spelling (`ask`, `accept-edits`, `auto`, `plan`, `bypass`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AcceptEdits => "accept-edits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::Bypass => "bypass",
        }
    }
}

impl std::fmt::Display for Posture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Posture {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "accept-edits" => Ok(Self::AcceptEdits),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            "bypass" => Ok(Self::Bypass),
            _ => Err("posture must be ask, accept-edits, auto, plan or bypass".to_string()),
        }
    }
}

/// How a vendor fulfills [`Posture::Auto`] when launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoApproval {
    /// Route approval requests through the vendor's automatic reviewer
    /// (Codex `--approve-for-me`, Muse `--approval-judge on`).
    VendorReviewer,
    /// Prompt a human on request (`on-request` with automatic review off).
    AskHuman,
    /// The vendor's `auto` posture is natively unattended (Claude `--permission-mode auto`,
    /// Grok, Antigravity `--mode auto`).
    Native,
}

impl AutoApproval {
    /// All [`AutoApproval`] choices in wire order.
    pub const ALL: [AutoApproval; 3] = [
        AutoApproval::VendorReviewer,
        AutoApproval::AskHuman,
        AutoApproval::Native,
    ];

    /// Wire and CLI spelling (`vendor-reviewer`, `ask-human`, `native`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VendorReviewer => "vendor-reviewer",
            Self::AskHuman => "ask-human",
            Self::Native => "native",
        }
    }
}

impl std::fmt::Display for AutoApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AutoApproval {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "vendor-reviewer" => Ok(Self::VendorReviewer),
            "ask-human" => Ok(Self::AskHuman),
            "native" => Ok(Self::Native),
            _ => Err("auto_approval must be vendor-reviewer, ask-human or native".to_string()),
        }
    }
}
