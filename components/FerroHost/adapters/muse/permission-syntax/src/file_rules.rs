//! Muse filesystem profile behavior for one caller-selected rule and profile.

use super::Profile;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileAccess {
    WorkspaceRead,
    WorkspaceWrite,
    ProtectedWrite,
    External,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileEffect {
    Allow,
    Deny,
    Ask,
}

pub enum FileCoverage {
    Exact,
    Stricter,
    Unsupported,
}

/// Native filesystem behavior. The caller decides how to apply its policy and proofs.
pub enum FileRuleOutcome<'a> {
    Report {
        coverage: FileCoverage,
        profile_evidence: Option<Profile<'a>>,
        note: &'static str,
    },
    DroppedAllow(&'static str),
    UnenforcedDeny(&'static str),
    UnenforcedAsk(&'static str),
}

impl FileAccess {
    /// Describe how Muse handles this single rule using the verified profile and sandbox choice.
    /// The caller asserts external confinement for the selected profile.
    pub fn translate<'a>(
        self,
        effect: FileEffect,
        scoped: bool,
        profile: Option<Profile<'a>>,
        sandbox_off: bool,
        confines_external: bool,
    ) -> FileRuleOutcome<'a> {
        use FileCoverage::{Exact, Stricter, Unsupported};
        use FileEffect::{Allow, Ask, Deny};
        use FileRuleOutcome::{DroppedAllow, Report, UnenforcedAsk, UnenforcedDeny};

        let report = |coverage, note| Report {
            coverage,
            profile_evidence: None,
            note,
        };
        match (self, effect) {
            (Self::WorkspaceRead, Allow) if scoped => report(
                Unsupported,
                "profiles read the workspace as a whole; a narrower allow is not narrowed and nothing was emitted",
            ),
            (Self::WorkspaceRead, Allow) => report(Exact, "profiles read the workspace"),
            (Self::WorkspaceRead, Deny) => UnenforcedDeny("no profile can hide workspace files"),
            (Self::WorkspaceRead, Ask) => UnenforcedAsk("workspace reads are not prompted"),

            (Self::WorkspaceWrite, Allow) if scoped => {
                DroppedAllow("profiles carry no path grammar")
            }
            (Self::WorkspaceWrite, Allow) if matches!(profile, Some(Profile::Workspace(_))) => {
                report(Exact, "the workspace profile grants workspace writes")
            }
            (Self::WorkspaceWrite, Allow) => {
                DroppedAllow("no verified workspace profile within the policy")
            }
            (Self::ProtectedWrite, Allow) => {
                DroppedAllow("the vendor has no protected-path concept")
            }
            (Self::WorkspaceWrite | Self::ProtectedWrite, Deny | Ask)
                if !sandbox_off && matches!(profile, Some(Profile::ReadOnly(_))) =>
            {
                let coverage = if self == Self::WorkspaceWrite && effect == Deny && !scoped {
                    Exact
                } else {
                    Stricter
                };
                report(
                    coverage,
                    "the read-only profile blocks every workspace write (stricter for a pattern, a class or an ask)",
                )
            }
            (Self::WorkspaceWrite | Self::ProtectedWrite, Deny) => UnenforcedDeny(if sandbox_off {
                "sandbox off removes the boundary the read-only profile relies on"
            } else {
                "no verified read-only profile can stand in for a scoped write deny"
            }),
            (Self::WorkspaceWrite | Self::ProtectedWrite, Ask) => UnenforcedAsk(if sandbox_off {
                "sandbox off removes the boundary the read-only profile relies on, so the write would run"
            } else {
                "no verified read-only profile to make writes prompt"
            }),

            (Self::External, Allow) => DroppedAllow("profiles have no external-path grant"),
            (Self::External, Deny | Ask) => {
                if let Some(profile) = profile.filter(|_| !sandbox_off && confines_external) {
                    Report {
                        coverage: if effect == Deny && !scoped {
                            Exact
                        } else {
                            Stricter
                        },
                        profile_evidence: Some(profile),
                        note: "the selected profile confines access to the workspace (asserted by the facts); every external path is blocked or prompts (stricter for a pattern)",
                    }
                } else {
                    let why = if sandbox_off {
                        "sandbox off leaves no boundary outside the workspace"
                    } else {
                        "no selected verified profile is proven to confine access to the workspace"
                    };
                    if effect == Deny {
                        UnenforcedDeny(why)
                    } else {
                        UnenforcedAsk(why)
                    }
                }
            }
        }
    }
}
