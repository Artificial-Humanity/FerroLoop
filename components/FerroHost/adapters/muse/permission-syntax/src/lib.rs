//! Read native Muse permission settings and render caller-selected permissions.

use std::path::{Path, PathBuf};

use ferrohost_contracts::{AutoApproval, NativePermissionSupport, Transport};
use serde_json::Value;

pub mod file_rules;

/// Native transports and automatic reviewer choices supported by the permission compiler.
pub const PERMISSION_SUPPORT: NativePermissionSupport = NativePermissionSupport::new(
    &[Transport::Pty, Transport::Msp],
    &[AutoApproval::VendorReviewer, AutoApproval::AskHuman],
);

/// The approvals-only bypass switch.
pub const DISABLE_APPROVAL: &str = "--disable-approval";
/// The separate sandbox-off switch.
pub const DISABLE_SANDBOX: &str = "--disable-sandbox";
/// The combined approval and sandbox bypass switch.
pub const YOLO: &str = "--yolo";

const APPROVAL_MODE: &str = "--approval-mode";
const APPROVAL_JUDGE: &str = "--approval-judge";
const PERMISSION_PROFILE: &str = "--permission-profile";
const SANDBOX_NETWORK: &str = "--sandbox-network";

/// User settings under the supplied home directory.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(".config").join("muse").join("settings.json")
}

/// Read the default profile, removing leading colons from the trimmed setting.
pub fn default_permission_profile(settings: &Value) -> Option<&str> {
    let profile = settings.pointer("/permissions/default_profile")?.as_str()?;
    Some(profile.trim().trim_start_matches(':'))
}

/// A native approval mode selected by the caller.
#[derive(Clone, Copy)]
pub enum ApprovalMode {
    Untrusted,
    OnRequest,
}

impl ApprovalMode {
    const fn value(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnRequest => "on-request",
        }
    }

    /// Render the approval mode followed by the caller's approval judge choice.
    pub fn args(self, judge_enabled: bool) -> [String; 4] {
        [
            APPROVAL_MODE,
            self.value(),
            APPROVAL_JUDGE,
            if judge_enabled { "on" } else { "off" },
        ]
        .map(str::to_owned)
    }

    /// Render the approval mode as one permission receipt entry.
    pub fn receipt(self) -> String {
        format!("{APPROVAL_MODE} {}", self.value())
    }
}

/// The requested posture. The caller decides whether the vendor judge is admitted.
#[derive(Clone, Copy)]
pub enum ApprovalIntent {
    Ask,
    AcceptEdits,
    Auto { judge_permitted: bool },
    Plan,
    Bypass,
}

/// How Muse will handle approval requests for this launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalBehavior {
    PromptUntrusted,
    RequestHuman,
    RequestJudge,
    BypassApprovals,
    BypassWithSandboxOff,
}

/// Selected approval and sandbox settings. Render them separately so a caller can place the
/// permission profile between the approval and sandbox arguments.
pub struct LaunchAxes {
    approval: ApprovalBehavior,
    sandbox_off: bool,
}

impl LaunchAxes {
    /// Use the strict prompting mode for shell asks, which Muse cannot scope to a pattern.
    /// A requested bypass with the sandbox off combines both switches into one.
    pub fn select(intent: ApprovalIntent, shell_ask: bool, sandbox_off: bool) -> Self {
        let approval = match intent {
            ApprovalIntent::Bypass if sandbox_off => ApprovalBehavior::BypassWithSandboxOff,
            ApprovalIntent::Bypass => ApprovalBehavior::BypassApprovals,
            ApprovalIntent::Ask | ApprovalIntent::Plan => ApprovalBehavior::PromptUntrusted,
            ApprovalIntent::AcceptEdits | ApprovalIntent::Auto { .. } if shell_ask => {
                ApprovalBehavior::PromptUntrusted
            }
            ApprovalIntent::Auto {
                judge_permitted: true,
            } => ApprovalBehavior::RequestJudge,
            ApprovalIntent::AcceptEdits
            | ApprovalIntent::Auto {
                judge_permitted: false,
            } => ApprovalBehavior::RequestHuman,
        };
        Self {
            approval,
            sandbox_off,
        }
    }

    pub fn approval(&self) -> ApprovalBehavior {
        self.approval
    }

    pub fn approval_args(&self) -> Vec<String> {
        match self.approval {
            ApprovalBehavior::PromptUntrusted => ApprovalMode::Untrusted.args(false).into(),
            ApprovalBehavior::RequestHuman => ApprovalMode::OnRequest.args(false).into(),
            ApprovalBehavior::RequestJudge => ApprovalMode::OnRequest.args(true).into(),
            ApprovalBehavior::BypassApprovals => vec![DISABLE_APPROVAL.to_owned()],
            ApprovalBehavior::BypassWithSandboxOff => vec![YOLO.to_owned()],
        }
    }

    /// The standalone sandbox argument, if it is still needed after the approval arguments.
    pub fn sandbox_arg(&self) -> Option<&'static str> {
        (self.sandbox_off && self.approval != ApprovalBehavior::BypassWithSandboxOff)
            .then_some(DISABLE_SANDBOX)
    }

    /// The argument carrying the sandbox choice. It may already appear on the approval axis.
    pub fn sandbox_receipt(&self) -> Option<&'static str> {
        if self.approval == ApprovalBehavior::BypassWithSandboxOff {
            Some(YOLO)
        } else {
            self.sandbox_arg()
        }
    }
}

/// A profile whose name and access ceiling have been verified by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile<'a> {
    ReadOnly(&'a str),
    Workspace(&'a str),
}

impl<'a> Profile<'a> {
    /// Prefer the strongest profile within the caller's ceiling. Equal ceilings are resolved
    /// by name so input order does not affect the choice.
    pub fn select(
        candidates: impl IntoIterator<Item = Self>,
        workspace_allowed: bool,
    ) -> Option<Self> {
        candidates
            .into_iter()
            .filter(|profile| workspace_allowed || matches!(profile, Self::ReadOnly(_)))
            .min_by_key(|profile| match *profile {
                Self::Workspace(id) => (0, id),
                Self::ReadOnly(id) => (1, id),
            })
    }

    fn id(self) -> &'a str {
        match self {
            Self::ReadOnly(id) | Self::Workspace(id) => id,
        }
    }

    pub fn args(self) -> [String; 2] {
        profile_args(self.id())
    }

    pub fn receipt(self) -> String {
        profile_receipt(self.id())
    }
}

/// Render the selected permission profile, keeping its ID in a single argument.
pub fn profile_args(id: &str) -> [String; 2] {
    [PERMISSION_PROFILE.to_owned(), id.to_owned()]
}

/// Render the same profile as one permission receipt entry.
pub fn profile_receipt(id: &str) -> String {
    format!("{PERMISSION_PROFILE} {id}")
}

/// A native sandbox network mode selected by the caller.
#[derive(Clone, Copy)]
pub enum NetworkMode {
    Restricted,
    Enabled,
    ProxyOnly,
}

impl NetworkMode {
    /// Recognize the exact receipt emitted for this mode.
    pub fn matches_receipt(self, receipt: &str) -> bool {
        receipt.split_once(' ') == Some((SANDBOX_NETWORK, self.value()))
    }

    const fn value(self) -> &'static str {
        match self {
            Self::Restricted => "restricted",
            Self::Enabled => "enabled",
            Self::ProxyOnly => "proxy-only",
        }
    }

    /// Render the selected network mode for the launch command.
    pub fn args(self) -> [String; 2] {
        [SANDBOX_NETWORK, self.value()].map(str::to_owned)
    }

    /// Render the same network mode as one permission receipt entry.
    pub fn receipt(self) -> String {
        format!("{SANDBOX_NETWORK} {}", self.value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_args_keep_the_selected_mode_and_judge_separate() {
        assert_eq!(
            ApprovalMode::Untrusted.args(false),
            ["--approval-mode", "untrusted", "--approval-judge", "off"],
        );
        assert_eq!(
            ApprovalMode::OnRequest.args(true),
            ["--approval-mode", "on-request", "--approval-judge", "on"],
        );
        assert_eq!(
            ApprovalMode::Untrusted.receipt(),
            "--approval-mode untrusted"
        );
    }

    #[test]
    fn selects_native_approval_behavior_without_implicitly_enabling_the_judge() {
        use ApprovalBehavior::{PromptUntrusted, RequestHuman, RequestJudge};
        use ApprovalIntent::{AcceptEdits, Ask, Auto, Plan};
        let auto_judge = Auto {
            judge_permitted: true,
        };
        let auto_human = Auto {
            judge_permitted: false,
        };
        for (intent, shell_ask, expected, mode, judge) in [
            (Ask, false, PromptUntrusted, "untrusted", "off"),
            (Plan, false, PromptUntrusted, "untrusted", "off"),
            (AcceptEdits, false, RequestHuman, "on-request", "off"),
            (AcceptEdits, true, PromptUntrusted, "untrusted", "off"),
            (auto_human, false, RequestHuman, "on-request", "off"),
            (auto_human, true, PromptUntrusted, "untrusted", "off"),
            (auto_judge, false, RequestJudge, "on-request", "on"),
            (auto_judge, true, PromptUntrusted, "untrusted", "off"),
        ] {
            let axes = LaunchAxes::select(intent, shell_ask, false);
            assert_eq!(axes.approval(), expected);
            assert_eq!(
                axes.approval_args(),
                ["--approval-mode", mode, "--approval-judge", judge],
            );
            assert_eq!(axes.sandbox_arg(), None);
            assert_eq!(axes.sandbox_receipt(), None);
        }
    }

    #[test]
    fn sandbox_off_combines_with_explicit_bypass_only() {
        let sandbox_only = LaunchAxes::select(ApprovalIntent::Ask, false, true);
        assert_eq!(
            sandbox_only.approval_args(),
            ["--approval-mode", "untrusted", "--approval-judge", "off"],
        );
        assert_eq!(sandbox_only.sandbox_arg(), Some("--disable-sandbox"));
        assert_eq!(sandbox_only.sandbox_receipt(), Some("--disable-sandbox"));

        let approvals_only = LaunchAxes::select(ApprovalIntent::Bypass, false, false);
        assert_eq!(approvals_only.approval_args(), ["--disable-approval"]);
        assert_eq!(approvals_only.sandbox_arg(), None);
        assert_eq!(approvals_only.sandbox_receipt(), None);

        let both = LaunchAxes::select(ApprovalIntent::Bypass, false, true);
        assert_eq!(both.approval_args(), ["--yolo"]);
        assert_eq!(both.sandbox_arg(), None);
        assert_eq!(both.sandbox_receipt(), Some("--yolo"));
    }

    #[test]
    fn selects_the_strongest_permitted_profile_with_a_stable_name_tie_break() {
        use Profile::{ReadOnly, Workspace};
        let profiles = [
            ReadOnly("ro-z"),
            Workspace("ws-z"),
            ReadOnly("ro-a"),
            Workspace("ws-a"),
        ];
        assert_eq!(Profile::select(profiles, true), Some(Workspace("ws-a")));
        assert_eq!(Profile::select(profiles, false), Some(ReadOnly("ro-a")));
        assert_eq!(
            Profile::select([ReadOnly("ro-a")], true),
            Some(ReadOnly("ro-a"))
        );
        assert_eq!(Profile::select([Workspace("ws-a")], false), None);
        assert_eq!(Profile::select([], true), None);
    }

    #[test]
    fn network_args_and_receipts_share_the_native_spellings() {
        for (mode, expected) in [
            (NetworkMode::Restricted, "restricted"),
            (NetworkMode::Enabled, "enabled"),
            (NetworkMode::ProxyOnly, "proxy-only"),
        ] {
            assert_eq!(mode.args(), ["--sandbox-network", expected]);
            assert_eq!(mode.receipt(), format!("--sandbox-network {expected}"));
            assert!(mode.matches_receipt(&mode.receipt()));
        }
    }

    #[test]
    fn profile_args_keep_the_id_in_one_argument() {
        assert_eq!(
            profile_args("verified profile"),
            ["--permission-profile", "verified profile"]
        );
        assert_eq!(
            profile_receipt("verified profile"),
            "--permission-profile verified profile"
        );
    }
}
