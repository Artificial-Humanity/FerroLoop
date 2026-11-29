//! Permission data that a launch or a catalog carries: the posture axis, how a vendor fulfills
//! [`Posture::Auto`], the sandbox axis, the named rule sets and the unenforced-defaults choice.
//!
//! Moved from `fl_core::permissions` (#635), which re-exports these types. The permission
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

/// The sandbox axis.
///
/// Moved from `fl_core::permissions` (#635), which re-exports it, because a catalog
/// [`crate::PermissionPreset`] carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxChoice {
    /// No OS sandbox under the rules.
    Off,
    /// Leave the vendor's sandbox as the vendor ships it.
    VendorDefault,
}

/// A named rule set: the capability rules of the spin-up form's rule presets.
///
/// Moved from `fl_core::permissions` (#635), which re-exports it as `Preset`, because a catalog
/// [`crate::PermissionPreset`] names one. The rules themselves (`Preset::policy` in `fl-core`)
/// stay with the permission policy and its compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RulePreset {
    /// Workspace reads allowed; workspace writes and the web denied. Shell, MCP and external
    /// access keep the canonical ask default.
    ReadOnly,
    /// Workspace reads and writes allowed; the web denied.
    Workspace,
    /// Workspace reads and writes and the web allowed.
    WorkspaceWeb,
    /// No rules: every capability at its canonical default, ready to edit.
    Custom,
}

impl RulePreset {
    pub const ALL: [RulePreset; 4] = [
        RulePreset::ReadOnly,
        RulePreset::Workspace,
        RulePreset::WorkspaceWeb,
        RulePreset::Custom,
    ];

    /// Wire spelling (`read-only`, `workspace`, `workspace-web`, `custom`).
    pub fn as_str(self) -> &'static str {
        match self {
            RulePreset::ReadOnly => "read-only",
            RulePreset::Workspace => "workspace",
            RulePreset::WorkspaceWeb => "workspace-web",
            RulePreset::Custom => "custom",
        }
    }
}

/// What a compile does with a canonical default or a requested deny the vendor cannot enforce.
///
/// Moved from `fl_core::permissions` (#668), which re-exports it, because a catalog
/// [`crate::PermissionPreset`] carries the acknowledgement that a launch of the preset sends.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum UnenforcedDefaults {
    /// Refuse the plan, naming the capability and vendor.
    #[default]
    Refuse,
    /// Emit the plan with its `unsupported` receipt and list the capability in
    /// `CompiledPlan::unenforced`. Whoever applies the plan must surface that list; the Owner's
    /// explicit acknowledgement is collected outside the compiler.
    Acknowledge,
}
