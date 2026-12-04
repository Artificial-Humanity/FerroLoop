//! Muse (spec §1 and §2, "Muse"): `--approval-mode`, `--permission-profile`, and the sandbox
//! pair `--disable-sandbox` / `--sandbox-network`. `--yolo` and `--disable-approval` exist
//! only for [`Posture::Bypass`] and are never derived from rules.
//!
//! A profile carries no glob grammar. The compiler picks a caller-verified profile whose
//! ceiling does not exceed what the policy allows; a rule a profile cannot express is
//! reported as the closest stricter profile, or refused when it is a deny.

use ferrohost_muse_permission_syntax::{
    ApprovalBehavior, ApprovalIntent, ApprovalMode, LaunchAxes, NetworkMode, Profile,
    file_rules::{FileAccess, FileCoverage, FileEffect, FileRuleOutcome},
};

use super::{Cx, surface_of};
use crate::permissions::facts::{ProfileCeiling, ProvenFact, Surface};
use crate::permissions::plan::{CompileRefusal, Origin, ReceiptClass, ReceiptSubject};
use crate::permissions::policy::{AutoApproval, Capability, Effect, Posture, Rule, SandboxChoice};

pub(super) fn compile(cx: &mut Cx) -> Result<(), CompileRefusal> {
    let vendor = cx.vendor;
    let posture = cx.policy.posture;
    let off = cx.policy.sandbox == SandboxChoice::Off;
    let bypass = posture == Posture::Bypass;

    // Determine the maximum ceiling the policy allows. The adapter selects a profile.
    let write_restricted = [Capability::FsWriteWorkspace, Capability::FsWriteProtected]
        .iter()
        .any(|c| cx.rules(*c).iter().any(|r| r.effect != Effect::Allow));
    let wants_workspace = !write_restricted
        && posture != Posture::Plan
        && cx
            .rules(Capability::FsWriteWorkspace)
            .iter()
            .any(|r| r.effect == Effect::Allow && r.pattern.is_none());
    let profile = Profile::select(
        cx.facts.muse_profiles.iter().map(|p| match p.ceiling {
            ProfileCeiling::ReadOnly => Profile::ReadOnly(&p.id),
            ProfileCeiling::Workspace => Profile::Workspace(&p.id),
        }),
        wants_workspace,
    );
    let read_only_selected = matches!(profile, Some(Profile::ReadOnly(_)));
    // The read-only profile is a boundary only while the sandbox is on: `--disable-sandbox`
    // removes it (see the plan and external-path branches).
    let boundary = read_only_selected && !off;
    if posture == Posture::Plan && !read_only_selected {
        return Err(CompileRefusal::PostureNotEnforceable {
            vendor,
            posture,
            reason: "plan needs a caller-verified read-only permission profile".into(),
        });
    }

    if posture == Posture::Plan && off {
        return Err(CompileRefusal::SandboxConflict {
            vendor,
            reason: "plan is carried by the read-only profile and the sandbox, which sandbox off removes".into(),
        });
    }

    // The adapter applies the native tightening for a shell ask.
    let shell_ask = cx
        .rules(Capability::ShellExec)
        .iter()
        .any(|r| r.effect == Effect::Ask);

    let intent = match posture {
        Posture::Ask => ApprovalIntent::Ask,
        Posture::AcceptEdits => ApprovalIntent::AcceptEdits,
        Posture::Auto => ApprovalIntent::Auto {
            judge_permitted: cx.auto_approval == AutoApproval::VendorReviewer,
        },
        Posture::Plan => ApprovalIntent::Plan,
        Posture::Bypass => ApprovalIntent::Bypass,
    };
    let axes = LaunchAxes::select(intent, shell_ask, off);
    let approval = axes.approval();
    let (note, class) = match posture {
        Posture::Bypass => (
            if approval == ApprovalBehavior::BypassWithSandboxOff {
                "bypass with the sandbox off: --yolo covers both axes"
            } else {
                "bypass of approvals only: --disable-approval leaves the sandbox axis alone"
            },
            ReceiptClass::Exact,
        ),
        Posture::Ask => ("ask for everything not trusted", ReceiptClass::Exact),
        Posture::AcceptEdits if approval == ApprovalBehavior::PromptUntrusted => (
            "tightened by a shell ask: on-request would run sandboxed commands without a prompt",
            ReceiptClass::StricterDowngrade,
        ),
        Posture::AcceptEdits => (
            "edits proceed under the profile; the model asks to escalate",
            ReceiptClass::Exact,
        ),
        Posture::Auto if approval == ApprovalBehavior::PromptUntrusted => (
            "tightened by a shell ask; the approval judge stays off: a reviewer spends tokens and needs admission",
            ReceiptClass::StricterDowngrade,
        ),
        Posture::Auto if approval == ApprovalBehavior::RequestJudge => (
            "approval requests are reviewed automatically by the vendor approval judge (auto_approval=vendor-reviewer)",
            ReceiptClass::Exact,
        ),
        Posture::Auto => (
            "the approval judge stays off (auto_approval=ask-human): approval requests ask a human",
            ReceiptClass::StricterDowngrade,
        ),
        Posture::Plan => (
            "plan is carried by the read-only profile",
            ReceiptClass::Exact,
        ),
    };
    let args = axes.approval_args();
    cx.args.extend(args.iter().cloned());
    let posture_requested = if posture == Posture::Auto {
        format!("posture Auto (auto_approval={})", cx.auto_approval.as_str())
    } else {
        format!("posture {posture:?}")
    };
    cx.push(
        ReceiptSubject::Posture,
        Origin::Axis,
        None,
        posture_requested,
        args,
        class,
        Surface::Posture,
        note,
    );

    match profile {
        Some(profile) => {
            let ceiling = match profile {
                Profile::ReadOnly(_) => ProfileCeiling::ReadOnly,
                Profile::Workspace(_) => ProfileCeiling::Workspace,
            };
            let a = Vec::from(profile.args());
            cx.args.extend(a.iter().cloned());
            cx.push(ReceiptSubject::Posture, Origin::Axis, None, "permission profile".to_owned(), a,
                ReceiptClass::Exact, Surface::FsRule,
                format!("the strongest caller-verified profile within the policy (ceiling {ceiling:?}); its content is asserted by the facts"));
        }
        None => cx.push(ReceiptSubject::Posture, Origin::Axis, None, "permission profile".to_owned(), vec![],
            ReceiptClass::Unsupported, Surface::FsRule,
            "no verified profile in the facts: the vendor default profile governs (unknown); only posture and sandbox flags are compiled"),
    }

    // Sandbox axis.
    cx.args.extend(axes.sandbox_arg().map(str::to_owned));
    cx.push(
        ReceiptSubject::Sandbox,
        Origin::Axis,
        None,
        format!("sandbox {}", if off { "off" } else { "vendor-default" }),
        axes.sandbox_receipt()
            .map(str::to_owned)
            .into_iter()
            .collect(),
        ReceiptClass::Exact,
        Surface::Sandbox,
        "separate axis from approvals; launch-fixed",
    );
    if cx.axes_only {
        return Ok(());
    }

    // Rules.
    let confines_external = profile.is_some() && cx.proves(&ProvenFact::ProfileConfinesExternal);
    let mut net = None;
    for cap in Capability::ALL {
        let rules = cx.rules(cap);
        let surface = surface_of(cap);
        let sub = ReceiptSubject::Capability(cap);
        if rules.is_empty() {
            if bypass {
                continue;
            }
            match cap {
                Capability::NetworkWeb if !off => {
                    let mode = NetworkMode::Restricted;
                    net = Some(mode);
                    cx.default_line(
                        cap,
                        surface,
                        vec![mode.receipt()],
                        ReceiptClass::StricterDowngrade,
                        "the canonical ask default is carried by the strictest network mode",
                    );
                }
                Capability::NetworkWeb => cx.default_line(
                    cap,
                    surface,
                    vec![],
                    ReceiptClass::Unsupported,
                    "sandbox off leaves the network open; the ask default is not enforced",
                ),
                Capability::FsWriteProtected if boundary => cx.default_line(
                    cap,
                    surface,
                    vec![],
                    ReceiptClass::StricterDowngrade,
                    "no protected-path concept: the read-only profile blocks every workspace write (stricter)",
                ),
                Capability::FsWriteProtected => cx.default_line(
                    cap,
                    surface,
                    vec![],
                    ReceiptClass::Unsupported,
                    if read_only_selected {
                        "sandbox off removes the read-only profile's boundary; the deny default is not enforced"
                    } else {
                        "the vendor has no protected-path concept; the deny default is not enforced"
                    },
                ),
                _ => cx.default_line(
                    cap,
                    surface,
                    vec![],
                    ReceiptClass::Exact,
                    "the approval mode and profile decide unmatched requests",
                ),
            }
            continue;
        }
        let file_access = match cap {
            Capability::FsReadWorkspace => Some(FileAccess::WorkspaceRead),
            Capability::FsWriteWorkspace => Some(FileAccess::WorkspaceWrite),
            Capability::FsWriteProtected => Some(FileAccess::ProtectedWrite),
            Capability::FsReadExternal | Capability::FsWriteExternal => Some(FileAccess::External),
            Capability::ShellExec | Capability::NetworkWeb | Capability::McpToolCall => None,
        };
        let restricted = rules.iter().any(|r| r.effect != Effect::Allow);
        let hard = cx.proves(&ProvenFact::HardDeny(cap));
        let emit_proven_deny = |cx: &mut Cx, r: &Rule| {
            cx.push(
                sub,
                Origin::Rule,
                Some(Effect::Deny),
                r.describe(),
                vec![],
                ReceiptClass::Exact,
                surface,
                "enforcement asserted by the facts (HardDeny)",
            );
        };
        let refuse_unless_hard = |cx: &mut Cx, r: &Rule, why: &str| {
            if hard {
                emit_proven_deny(cx, r);
                Ok(())
            } else {
                Err(cx.refuse_deny(r, why))
            }
        };
        let mut ask_seen = false;
        for r in &rules {
            if let Some(access) = file_access {
                if restricted
                    && r.effect == Effect::Allow
                    && matches!(access, FileAccess::WorkspaceWrite | FileAccess::External)
                {
                    cx.withdrawn_allow(r, surface);
                    continue;
                }
                // An external hard deny provides direct enforcement evidence before considering a
                // profile. Workspace restrictions first try the native read-only boundary.
                if hard && r.effect == Effect::Deny && access == FileAccess::External {
                    emit_proven_deny(cx, r);
                    continue;
                }
                let effect = match r.effect {
                    Effect::Allow => FileEffect::Allow,
                    Effect::Deny => FileEffect::Deny,
                    Effect::Ask => FileEffect::Ask,
                };
                match access.translate(effect, r.pattern.is_some(), profile, off, confines_external)
                {
                    FileRuleOutcome::Report {
                        coverage,
                        profile_evidence,
                        note,
                    } => cx.push(
                        sub,
                        Origin::Rule,
                        Some(r.effect),
                        r.describe(),
                        profile_evidence.into_iter().map(Profile::receipt).collect(),
                        match coverage {
                            FileCoverage::Exact => ReceiptClass::Exact,
                            FileCoverage::Stricter => ReceiptClass::StricterDowngrade,
                            FileCoverage::Unsupported => ReceiptClass::Unsupported,
                        },
                        surface,
                        note,
                    ),
                    FileRuleOutcome::DroppedAllow(why) => cx.dropped_allow(r, surface, why),
                    FileRuleOutcome::UnenforcedDeny(why) => refuse_unless_hard(cx, r, why)?,
                    FileRuleOutcome::UnenforcedAsk(why) => {
                        return Err(CompileRefusal::UnenforceableAsk {
                            vendor,
                            rule: r.describe(),
                            reason: why.into(),
                        });
                    }
                }
                continue;
            }
            match (cap, r.effect) {
                (Capability::ShellExec, Effect::Deny) => refuse_unless_hard(cx, r, "profiles carry no command grammar and no proven shell deny")?,
                (Capability::ShellExec, Effect::Ask) => {
                    ask_seen = true;
                    cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec![ApprovalMode::Untrusted.receipt()], ReceiptClass::StricterDowngrade, surface,
                        "no pattern-scoped ask: the approval mode is tightened to untrusted (every command prompts) and allows of shell are withdrawn");
                }
                (Capability::McpToolCall, Effect::Ask) => return Err(CompileRefusal::UnenforceableAsk {
                    vendor, rule: r.describe(), reason: "no proven MCP prompt control: Muse's approval mode does not gate MCP calls, so the ask would run".into() }),
                (Capability::ShellExec | Capability::McpToolCall, Effect::Allow) => {
                    if ask_seen { cx.withdrawn_allow(r, surface) } else { cx.dropped_allow(r, surface, "profiles carry no grammar for this capability") }
                }
                (Capability::McpToolCall, Effect::Deny) => refuse_unless_hard(cx, r, "no proven native MCP deny")?,
                (Capability::NetworkWeb, _) => {}
                _ => unreachable!("filesystem capabilities are handled above"),
            }
        }
        if cap == Capability::FsWriteProtected {
            if boundary {
                cx.protected_class_defaults(ReceiptClass::StricterDowngrade, vec![],
                    "no protected-path concept: the read-only profile blocks every workspace write (stricter)");
            } else {
                cx.protected_class_defaults(
                    ReceiptClass::Unsupported,
                    vec![],
                    if read_only_selected {
                        "sandbox off removes the read-only profile's boundary; the deny default is not enforced"
                    } else {
                        "the vendor has no protected-path concept; the deny default is not enforced"
                    },
                );
            }
        }
        if cap == Capability::NetworkWeb {
            if restricted {
                if off {
                    let r = rules
                        .iter()
                        .find(|r| r.effect != Effect::Allow)
                        .expect("restricted");
                    return Err(if r.effect == Effect::Deny {
                        cx.refuse_deny(r, "sandbox off leaves the network open")
                    } else {
                        CompileRefusal::UnenforceableAsk {
                            vendor,
                            rule: r.describe(),
                            reason: "sandbox off".into(),
                        }
                    });
                }
                let mode = NetworkMode::Restricted;
                net = Some(mode);
                for r in &rules {
                    if r.effect == Effect::Allow {
                        cx.withdrawn_allow(r, surface);
                    } else {
                        let exact = r.effect == Effect::Deny && r.pattern.is_none();
                        cx.push(sub, Origin::Rule, Some(r.effect), r.describe(), vec![mode.receipt()],
                            if exact { ReceiptClass::Exact } else { ReceiptClass::StricterDowngrade }, surface,
                            "network mode restricted (a domain deny or an ask has no native form: every host is blocked)");
                    }
                }
            } else if rules.iter().any(|r| r.pattern.is_none()) {
                let mode = NetworkMode::Enabled;
                net = Some(mode);
                for r in &rules {
                    cx.push(
                        sub,
                        Origin::Rule,
                        Some(Effect::Allow),
                        r.describe(),
                        if off { vec![] } else { vec![mode.receipt()] },
                        ReceiptClass::Exact,
                        surface,
                        if off {
                            "sandbox off: the network is already open; no flag is emitted"
                        } else {
                            "network mode enabled"
                        },
                    );
                }
            } else if off {
                // `--sandbox-network` is not emitted under `--disable-sandbox`: the network is open
                // to every host, so the domain scope is not enforced.
                for r in &rules {
                    cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(), vec![], ReceiptClass::Unsupported, surface,
                        "sandbox off leaves the network open to every host; the domain scope is not enforced and no flag is emitted");
                }
                if !bypass {
                    cx.default_line(cap, surface, vec![], ReceiptClass::Unsupported,
                        "sandbox off leaves the network open; the ask default for every other host is not enforced");
                }
            } else {
                let mode = NetworkMode::ProxyOnly;
                net = Some(mode);
                for r in &rules {
                    cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(), vec![mode.receipt()],
                        ReceiptClass::StricterDowngrade, surface,
                        "no domain grammar: the mode degrades to proxy-only, the honest middle. The proxy's own allowlist governs, and it may be broader than the requested domains; it is outside this plan");
                }
            }
        }
    }
    if let (Some(mode), false) = (net, off) {
        cx.args.extend(mode.args());
    }
    Ok(())
}
