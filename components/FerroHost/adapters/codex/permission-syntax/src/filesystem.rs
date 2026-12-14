//! Native receipt details for filesystem decisions already made by the policy compiler.

use crate::SandboxMode;

pub(crate) const WORKSPACE_WRITE_TABLE: &str = "sandbox_workspace_write";
pub(crate) const WRITABLE_ROOTS_KEY: &str = "writable_roots";
pub(crate) const TEMP_EXCLUSION_KEYS: [&str; 2] = ["exclude_slash_tmp", "exclude_tmpdir_env_var"];

/// Codex configuration override for full-disk reads inside a sandbox.
pub const FULL_DISK_READ_OVERRIDE: &str = "sandbox_permissions=[\"disk-full-read-access\"]";

/// The type of restriction admitted by the policy compiler.
#[derive(Clone, Copy)]
pub enum FilesystemRestriction {
    Deny,
    Ask,
}

/// Native settings and explanatory text for admitted filesystem receipt lines.
pub enum FilesystemReceipt<'a> {
    WorkspaceReadDefault,
    WorkspaceReadBroad,
    WorkspaceReadScoped,
    WorkspaceWriteBlocked {
        broad_deny: bool,
    },
    WorkspaceWriteAllowed(SandboxMode),
    ProtectedWriteReadOnly,
    ProtectedWriteDefaultUnsupported,
    ExternalReadBlocked(FilesystemRestriction),
    ExternalReadFullDisk {
        sandbox_off: bool,
    },
    ExternalWriteBlocked {
        restriction: FilesystemRestriction,
        exclude_tmp: bool,
    },
    ExternalWriteUnrestricted,
    WritableRoot(&'a str),
    SandboxScopeDefault,
}

impl FilesystemReceipt<'_> {
    pub fn render(self) -> (Vec<String>, &'static str) {
        match self {
            Self::WorkspaceReadDefault => (
                vec![],
                "workspace reads are not gated by the sandbox; the ask default is not enforced",
            ),
            Self::WorkspaceReadBroad => (vec![], "the workspace is readable in every sandbox mode"),
            Self::WorkspaceReadScoped => (
                vec![],
                "no path scope exists for reads; the whole workspace stays readable and nothing was emitted",
            ),
            Self::WorkspaceWriteBlocked { broad_deny } => (
                vec![SandboxMode::ReadOnly.receipt()],
                if broad_deny {
                    "read-only sandbox"
                } else {
                    "the workspace-write sandbox cannot scope a path or prompt; read-only sandbox used (stricter)"
                },
            ),
            Self::WorkspaceWriteAllowed(mode) => (vec![mode.receipt()], "workspace-write sandbox"),
            Self::ProtectedWriteReadOnly => (
                vec![SandboxMode::ReadOnly.receipt()],
                "no protected-path concept: the read-only sandbox denies every write (stricter)",
            ),
            Self::ProtectedWriteDefaultUnsupported => (
                vec![],
                "the vendor has no protected-path concept; the deny default is not enforced",
            ),
            Self::ExternalReadBlocked(restriction) => (
                vec!["no disk-full-read-access".to_owned()],
                match restriction {
                    FilesystemRestriction::Deny => {
                        "the sandbox read scope excludes external paths unless disk-full-read-access is set; all external reads are blocked (stricter for a pattern)"
                    }
                    FilesystemRestriction::Ask => {
                        "external reads are blocked and escalate to a prompt"
                    }
                },
            ),
            Self::ExternalReadFullDisk { sandbox_off: true } => {
                (vec![], "sandbox off already reads the whole disk")
            }
            Self::ExternalReadFullDisk { sandbox_off: false } => (
                vec![FULL_DISK_READ_OVERRIDE.to_owned()],
                "full-disk read (includes the workspace)",
            ),
            Self::ExternalWriteBlocked {
                restriction,
                exclude_tmp,
            } => (
                if exclude_tmp {
                    TEMP_EXCLUSION_KEYS
                        .map(|key| format!("{WORKSPACE_WRITE_TABLE}.{key}=true"))
                        .into()
                } else {
                    vec![]
                },
                match restriction {
                    FilesystemRestriction::Deny => {
                        "writes outside the workspace and the writable roots are blocked by the sandbox; /tmp and $TMPDIR are excluded from the default writable set"
                    }
                    FilesystemRestriction::Ask => {
                        "writes outside the writable roots are blocked and escalate to a prompt; /tmp and $TMPDIR are excluded from the default writable set"
                    }
                },
            ),
            Self::ExternalWriteUnrestricted => (
                vec![],
                "sandbox off writes anywhere (wider than the request; chosen by the sandbox axis)",
            ),
            Self::WritableRoot(root) => (
                vec![format!(
                    "{WORKSPACE_WRITE_TABLE}.{WRITABLE_ROOTS_KEY} += {root}"
                )],
                "explicit writable root (absolute)",
            ),
            Self::SandboxScopeDefault => (
                vec![],
                "the sandbox scope applies; leaving it needs an escalation prompt",
            ),
        }
    }
}
