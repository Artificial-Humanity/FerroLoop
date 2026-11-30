//! The `Launch` contract and its data: launch and resume requests, the prepared launch plan,
//! launch prerequisite refusals and sign-in issues, shared-daemon launch evidence, and the CLI
//! launch spec and options.
//!
//! The data types moved from `fl_core::vendor_adapter` and `fl_wire::vendor_adapter` (#635),
//! which re-export them under their old paths.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::adapter::Adapter;
use crate::error::VendorAdapterError;
use crate::identity::AdapterIdentityBinding;
use crate::permissions::{AutoApproval, Posture};

fn default_remote_control() -> bool {
    true
}

/// Input parameters for preparing a vendor CLI launch plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorLaunchRequest {
    pub binding: AdapterIdentityBinding,
    pub persona: String,
    pub model: Option<String>,
    pub thinking_effort: Option<String>,
    pub initial_prompt: String,
    pub cwd: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub remote_control: bool,
    #[serde(default)]
    pub posture: crate::permissions::Posture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approval: Option<crate::permissions::AutoApproval>,
    /// The per-session permission arguments the caller already compiled for this launch
    /// (FerroLoop: `fl_core::permissions::compile_launch` of the agent's stored launch
    /// permission). When present, the adapter puts exactly these where its permission flags go,
    /// compiles no permission flag of its own from `posture` and `auto_approval`, and reports
    /// them in [`VendorLaunchPlan::permission_args`]. Absent (an older caller): the adapter
    /// compiles `posture` with `auto_approval` itself. Left out of the JSON when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_args: Option<Vec<String>>,
}

/// Prepared command-line and environment plan for launching a vendor CLI in a runtime session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorLaunchPlan {
    pub vendor_id: String,
    pub binary: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub remote_control: bool,
    /// The per-session permission arguments the adapter compiled for this launch
    /// (`fl_core::permissions::compile_launch`), in order. They are already in [`Self::argv`];
    /// this copy says which arguments carry the permission policy, so the caller can record
    /// them. Empty when the adapter does not report them. Absent in JSON from an older adapter,
    /// and left out of the JSON when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_args: Vec<String>,
}

/// Request to attach to or resume an existing vendor session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachOrResumeRequest {
    pub binding: AdapterIdentityBinding,
    pub vendor_session_id: String,
    pub control_endpoint: Option<String>,
    pub cwd: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<String>,
    #[serde(default = "default_remote_control")]
    pub remote_control: bool,
    #[serde(default)]
    pub posture: crate::permissions::Posture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approval: Option<crate::permissions::AutoApproval>,
    /// See [`VendorLaunchRequest::permission_args`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_args: Option<Vec<String>>,
}

impl AttachOrResumeRequest {
    pub fn new(binding: AdapterIdentityBinding, vendor_session_id: impl Into<String>) -> Self {
        Self {
            binding,
            vendor_session_id: vendor_session_id.into(),
            control_endpoint: None,
            cwd: None,
            home_dir: None,
            persona: None,
            model: None,
            thinking_effort: None,
            remote_control: true,
            posture: crate::permissions::Posture::default(),
            auto_approval: None,
            permission_args: None,
        }
    }
}

/// A launch prerequisite that is unavailable before a vendor process is started.
/// Separate from launch-plan validation and runtime failures, so schedulers do not spend
/// their crash budget waiting for an external prerequisite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPrerequisiteRefusal {
    pub code: String,
    pub detail: String,
}

/// A managed vendor sign-in problem observed before a hosted seat is launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchSignInIssue {
    /// The sign-in cached by the daemon was rejected.
    Rejected,
    /// The daemon reports no usable sign-in.
    NotSignedIn,
    /// The probe did not establish the daemon's sign-in status.
    Inconclusive,
}

impl LaunchSignInIssue {
    // The Codex wording moves to `ferrohost-codex` in FerroHost migration phase 4 (#635).
    pub const fn message(self) -> &'static str {
        match self {
            Self::Rejected => {
                "The managed Codex daemon rejected its sign-in. A hosted seat will wait at the sign-in screen until the daemon has a usable sign-in. Run `codex login`, then run `systemctl --user restart codex-app-server-daemon.service` to clear the rejected token from memory."
            }
            Self::NotSignedIn => {
                "The managed Codex daemon has no usable sign-in. A hosted seat will wait at the sign-in screen until the daemon has a usable sign-in. Run `codex login`, then run `systemctl --user restart codex-app-server-daemon.service` so the daemon loads the sign-in."
            }
            Self::Inconclusive => "Codex sign-in not verified.",
        }
    }

    pub const fn blocks_remodel(self) -> bool {
        matches!(self, Self::Rejected | Self::NotSignedIn)
    }
}

/// A shared daemon endpoint and peer returned by an existing launch prerequisite check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorDaemonLaunchEvidence {
    pub config_home: PathBuf,
    pub socket: PathBuf,
    /// Filesystem socket identity: device, inode, ctime seconds, ctime nanoseconds.
    pub socket_identity: Option<(u64, u64, i64, i64)>,
    pub peer_pid: Option<u32>,
}

impl VendorDaemonLaunchEvidence {
    pub fn socket_identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};

            let metadata = std::fs::metadata(path).ok()?;
            metadata.file_type().is_socket().then(|| {
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }
}

/// The command a runtime session starts in place of a blank shell: run as an argument vector,
/// never through a shell, so no argument needs quoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Environment variables set for the command.
    pub env: Vec<(String, String)>,
    /// The program, then its arguments.
    pub argv: Vec<String>,
}

/// Per-session launch options interpreted by the vendor's CLI adapter (`VendorCliAdapter` in
/// `fl-wire` today).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorLaunchOptions {
    /// Whether the session should start with the vendor's remote-control / remote-interface
    /// bridge enabled when supported by the vendor CLI (`true` by default).
    pub remote_control: bool,
    /// Permission posture compiled into the vendor's launch flags (`Posture::Auto` by default).
    pub posture: Posture,
    /// Explicit [`AutoApproval`] choice used when `posture == Posture::Auto`. When `None`, the
    /// vendor's compiler default (`fl_core::permissions::Vendor::default_auto_approval`) is used.
    pub auto_approval: Option<AutoApproval>,
    /// The per-session permission arguments the caller already compiled, as
    /// [`VendorLaunchRequest::permission_args`]: when `Some`, the adapter uses exactly these in
    /// place of the flags it would compile from `posture` and `auto_approval`.
    pub permission_args: Option<Vec<String>>,
}

impl Default for VendorLaunchOptions {
    fn default() -> Self {
        Self {
            remote_control: true,
            posture: Posture::Auto,
            auto_approval: None,
            permission_args: None,
        }
    }
}

/// The `Launch` contract: launch prerequisites, sign-in and the launch and resume plans for one
/// vendor CLI.
///
/// FerroLoop has two launch tiers in phase 1 (#635), and both implement this contract. The Hub
/// asks the host tier (`fl_core::VendorHostAdapter`) for a [`VendorLaunchPlan`] first and falls
/// back to the CLI tier (`fl_wire::vendor_adapter::VendorCliAdapter`). The CLI tier's launch spec
/// builders stay on that FerroLoop trait: they return a `String` error that the Hub reports
/// differently, and their permission flags come from the FerroLoop permission compiler.
///
/// Every method except [`Self::default_binary`] has a default, so an adapter implements only
/// what its vendor supports.
pub trait Launch: Adapter {
    /// Default executable name for this vendor CLI.
    fn default_binary(&self) -> &str;

    /// Whether tool commands execute under the hosted CLI process tree.
    fn tool_processes_descend_from_cli(&self) -> bool {
        true
    }

    /// Whether a launch with `thinking_level` (already a plain token) can honour it. The default
    /// refuses: a vendor with no launch option for it must not report a level it never applied.
    /// An `Err` is an actionable message for the operator.
    fn check_thinking_level(&self, _model: Option<&str>, _level: &str) -> Result<(), String> {
        Err(format!(
            "vendor `{}` does not support thinking_level; omit it",
            self.vendor_id()
        ))
    }

    /// Reuse the launch prerequisite check to capture an optional daemon identity.
    /// Implementations must not perform an additional probe.
    fn preflight_launch_with_daemon(
        &self,
        config_home: Option<&Path>,
    ) -> Result<Option<VendorDaemonLaunchEvidence>, LaunchPrerequisiteRefusal> {
        self.preflight_launch(config_home).map(|()| None)
    }

    /// Read-only connectivity check immediately before a hosted launch. The configuration
    /// home is the effective directory pinned into the child.
    fn preflight_launch(
        &self,
        _config_home: Option<&Path>,
    ) -> Result<(), LaunchPrerequisiteRefusal> {
        Ok(())
    }

    /// Check sign-in on the managed daemon for an explicit hosted launch. The configuration
    /// home and working directory match the launch plan. `None` means verified or inapplicable.
    fn probe_launch_auth(&self, _config_home: &Path, _cwd: &Path) -> Option<LaunchSignInIssue> {
        None
    }

    /// Build a deterministic launch plan (`argv`, `env`, `cwd`, `remote_control`) for starting a
    /// new hosted session of this vendor. The default is `Unsupported`: the CLI tier builds its
    /// launch spec with its own FerroLoop method instead.
    fn prepare_launch(
        &self,
        _request: &VendorLaunchRequest,
    ) -> Result<VendorLaunchPlan, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "prepare_launch".to_string(),
            reason: format!(
                "vendor `{}` does not support host launch plans",
                self.vendor_id()
            ),
        })
    }

    /// Build a deterministic resume launch plan (`argv`, `env`, `cwd`, `remote_control`) for
    /// resuming an existing session identified by `request.vendor_session_id`. The Hub falls
    /// back to the CLI tier on `Unsupported`.
    fn prepare_resume(
        &self,
        _request: &AttachOrResumeRequest,
    ) -> Result<VendorLaunchPlan, VendorAdapterError> {
        Err(VendorAdapterError::Unsupported {
            vendor: self.vendor_id().to_string(),
            operation: "prepare_resume".to_string(),
            reason: format!(
                "vendor `{}` does not support CLI resume launch plans",
                self.vendor_id()
            ),
        })
    }
}
