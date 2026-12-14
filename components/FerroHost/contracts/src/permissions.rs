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

/// How fl reaches the vendor process. Part of the change-class key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Pty,
    Print,
    AppServer,
    Msp,
}

/// Static native forms that the permission compiler can target for one vendor.
/// Callers still supply the transport and facts of the selected launch.
#[derive(Clone, Copy)]
pub struct NativePermissionSupport {
    transports: &'static [Transport],
    auto_approvals: &'static [AutoApproval],
}

impl NativePermissionSupport {
    /// The first reviewer is the vendor's default.
    ///
    /// # Panics
    ///
    /// Panics if the reviewer list is empty.
    pub const fn new(
        transports: &'static [Transport],
        auto_approvals: &'static [AutoApproval],
    ) -> Self {
        assert!(
            !auto_approvals.is_empty(),
            "native permission support requires a default reviewer"
        );
        Self {
            transports,
            auto_approvals,
        }
    }

    pub const fn transports(self) -> &'static [Transport] {
        self.transports
    }

    pub const fn auto_approvals(self) -> &'static [AutoApproval] {
        self.auto_approvals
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

/// Native inputs to the application's permission catalog compiler.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatalogPermissionMetadata {
    /// The catalog's reference PTY launch uses a shared app-server. Actual launch facts
    /// are selected separately when preparing a session.
    pub remote_app_server: bool,
    pub tailored_presets: &'static [TailoredPermissionPreset],
}

/// An axis an adapter's preset description can make a claim about.
#[derive(Debug, Clone, Copy)]
pub enum PermissionAxis {
    Posture,
    Sandbox,
    ApprovalReviewer,
}

/// A limitation to disclose alongside a tailored preset description.
#[derive(Debug, Clone, Copy)]
pub enum TailoredPresetNote {
    /// The shared app-server supplies additional writable folders.
    HostedWritableRoots,
    /// MCP tool calls do not prompt for approval.
    UngatedMcp,
    /// The vendor's own settings govern behavior the preset does not describe.
    VendorSettings,
    /// A vendor-specific sentence.
    Text(&'static str),
}

/// An adapter's candidate for an axes-only, vendor-specific permission preset.
/// The caller compiles and validates it before serving a [`crate::PermissionPreset`].
#[derive(Debug, Clone, Copy)]
pub struct TailoredPermissionPreset {
    /// A stable id prefixed with the vendor id.
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// Limitations to append to the description in display order.
    pub notes: &'static [TailoredPresetNote],
    pub posture: Posture,
    pub sandbox: SandboxChoice,
    pub auto_approval: Option<AutoApproval>,
    /// The exact native receipt entries the fixed description relies on.
    pub describes: &'static [(PermissionAxis, &'static [&'static str])],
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
