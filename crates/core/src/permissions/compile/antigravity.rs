//! Antigravity `agy` (spec §1 and §2, "Antigravity"): `--mode`, and
//! `--dangerously-skip-permissions` only for bypass. `permissions.allow` holds exact
//! `command(<exact command>)` entries: a canonical shell prefix compiles by enumeration of the
//! exact commands the caller supplied, never by a prefix or glob. One boolean,
//! `allowNonWorkspaceAccess`, stands for both external read and external write.
//! `artifactReviewPolicy` is left unmanaged. Settings go inline through `--settings`
//! (session-only, never saved), so no shared vendor file is written.

use super::{Cx, safe_token, surface_of};
use crate::permissions::facts::{ProvenFact, Surface};
use crate::permissions::plan::{CompileRefusal, Origin, ReceiptClass, ReceiptSubject};
use crate::permissions::policy::{Capability, Effect, Pattern, Posture};
use ferrohost_antigravity_permission_syntax::{
    ACCEPT_EDITS_ARGS, AUTO_ARGS, BYPASS_ARGS, CommandRule, CommandSelector,
    ExactCommandEnumeration, PLAN_ARGS, command_entry, settings_args,
};

fn command_selector(pattern: Option<&Pattern>) -> CommandSelector<'_> {
    match pattern {
        None => CommandSelector::Any,
        Some(Pattern::ArgvPrefix { argv }) => CommandSelector::ArgvPrefix(argv),
        Some(Pattern::ShellGlob { glob }) => CommandSelector::ShellGlob(glob),
        Some(_) => CommandSelector::Unsupported,
    }
}

pub(super) fn compile(cx: &mut Cx) -> Result<(), CompileRefusal> {
    let vendor = cx.vendor;
    let posture = cx.policy.posture;
    let bypass = posture == Posture::Bypass;

    let (args, note, posture_class): (&[&str], &str, ReceiptClass) = match posture {
        Posture::Ask if cx.axes_only => {
            return Err(CompileRefusal::PostureNotEnforceable {
                vendor,
                posture,
                reason: "no explicit ask mode exists on the Antigravity CLI".into(),
            });
        }
        Posture::Ask => (
            &[],
            "no flag: no explicit ask mode exists, so the vendor's default mode governs and is not pinned by this plan",
            ReceiptClass::Unsupported,
        ),
        Posture::AcceptEdits => (ACCEPT_EDITS_ARGS, "launch flag", ReceiptClass::Exact),
        Posture::Auto => (AUTO_ARGS, "launch flag", ReceiptClass::Exact),
        Posture::Plan => (PLAN_ARGS, "launch flag", ReceiptClass::Exact),
        Posture::Bypass => (BYPASS_ARGS, "bypass; restart required", ReceiptClass::Exact),
    };
    let args: Vec<_> = args.iter().copied().map(str::to_owned).collect();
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
        posture_class,
        Surface::Posture,
        note,
    );
    let sandbox_off = cx.policy.sandbox == crate::permissions::policy::SandboxChoice::Off;
    cx.push(
        ReceiptSubject::Sandbox,
        Origin::Axis,
        None,
        format!("sandbox {}", if sandbox_off { "off" } else { "vendor-default" }),
        vec![],
        if sandbox_off {
            ReceiptClass::Unsupported
        } else {
            ReceiptClass::Exact
        },
        Surface::Sandbox,
        if sandbox_off {
            "no sandbox-off flag exists: nothing is emitted and terminal restrictions stay as the vendor ships them"
        } else {
            "no --sandbox flag is compiled; terminal restrictions stay as the vendor ships them"
        },
    );
    cx.push(
        ReceiptSubject::Posture,
        Origin::Axis,
        None,
        "artifactReviewPolicy".to_owned(),
        vec![],
        ReceiptClass::Unsupported,
        Surface::Posture,
        "a vendor-local review posture with no canonical counterpart: left unmanaged",
    );
    if cx.axes_only {
        return Ok(());
    }

    let mut enumeration = ExactCommandEnumeration::default();
    let shell_rules = cx.rules(Capability::ShellExec);
    let shell_selectors: Vec<_> = shell_rules
        .iter()
        .map(|rule| CommandRule {
            selector: command_selector(rule.pattern.as_ref()),
            blocks: rule.effect != Effect::Allow,
        })
        .collect();
    let mut non_ws: Option<bool> = None;

    for cap in Capability::ALL {
        let rules = cx.rules(cap);
        let surface = surface_of(cap);
        let sub = ReceiptSubject::Capability(cap);
        if rules.is_empty() {
            if bypass {
                continue;
            }
            match cap {
                Capability::FsReadExternal | Capability::FsWriteExternal => {
                    non_ws = Some(false);
                    cx.default_line(cap, surface, vec!["allowNonWorkspaceAccess=false".to_owned()], ReceiptClass::Exact,
                        "outside-workspace access prompts; one boolean stands for read and write");
                }
                Capability::FsWriteProtected | Capability::NetworkWeb | Capability::McpToolCall => cx.default_line(cap, surface, vec![], ReceiptClass::Unsupported,
                    "the vendor has no grammar for this capability; the default is not enforced"),
                _ => cx.default_line(cap, surface, vec![], ReceiptClass::Exact, "the mode and the prompt decide unmatched requests"),
            }
            continue;
        }
        let hard = cx.proves(&ProvenFact::HardDeny(cap));
        let restricted = rules.iter().any(|r| r.effect != Effect::Allow);
        let mut ask_seen = false;
        for r in &rules {
            if r.effect == Effect::Deny {
                // Every deny needs a proven hard restriction: nothing here denies natively.
                if hard {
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
                    continue;
                }
                return Err(cx.refuse_deny(
                    r,
                    match cap {
                        Capability::FsReadExternal | Capability::FsWriteExternal => {
                            "allowNonWorkspaceAccess=false asks; it is not a proven hard deny"
                        }
                        _ => "the vendor has no native deny for this capability",
                    },
                ));
            }
            match (cap, r.effect) {
                (_, Effect::Deny) => unreachable!("a deny is settled before the match"),
                (Capability::FsReadWorkspace, Effect::Allow) => cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(), vec![],
                    if r.pattern.is_none() { ReceiptClass::Exact } else { ReceiptClass::Unsupported }, surface,
                    if r.pattern.is_none() { "the workspace is readable" } else { "the workspace is readable as a whole; a narrower allow is not narrowed and nothing was emitted" }),
                (Capability::FsReadWorkspace, Effect::Ask) => return Err(CompileRefusal::UnenforceableAsk {
                    vendor, rule: r.describe(), reason: "workspace reads are not prompted".into() }),
                (Capability::FsWriteWorkspace, Effect::Allow) => {
                    if restricted {
                        cx.withdrawn_allow(r, surface);
                    } else if r.pattern.is_none() && matches!(posture, Posture::AcceptEdits | Posture::Auto) {
                        cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(), vec![], ReceiptClass::Exact, surface,
                            "the mode accepts workspace edits");
                    } else if r.pattern.is_none() {
                        cx.dropped_allow(r, surface, "no flag allows workspace edits outside accept-edits or auto");
                    } else {
                        cx.dropped_allow(r, surface, "no path grammar");
                    }
                }
                (Capability::FsWriteWorkspace | Capability::FsWriteProtected, Effect::Ask) => cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec![],
                    ReceiptClass::StricterDowngrade, surface, "every write prompts under this posture (stricter for a pattern)"),
                (Capability::FsReadExternal | Capability::FsWriteExternal, Effect::Ask) => {
                    non_ws = Some(false);
                    cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec!["allowNonWorkspaceAccess=false".to_owned()],
                        ReceiptClass::StricterDowngrade, surface, "one boolean stands for external read and write; false prompts for both");
                }
                (Capability::FsReadExternal | Capability::FsWriteExternal, Effect::Allow) => {
                    let other = if cap == Capability::FsReadExternal { Capability::FsWriteExternal } else { Capability::FsReadExternal };
                    let other_ok = {
                        let o = cx.rules(other);
                        !o.is_empty() && o.iter().all(|x| x.effect == Effect::Allow && x.pattern.is_none())
                    };
                    if restricted {
                        cx.withdrawn_allow(r, surface);
                    } else if r.pattern.is_some() {
                        cx.dropped_allow(r, surface, "no path grammar: the boolean opens every external path");
                    } else if !other_ok {
                        cx.dropped_allow(r, surface, "the single boolean would also open the other external capability");
                    } else {
                        non_ws = Some(true);
                        cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(), vec!["allowNonWorkspaceAccess=true".to_owned()],
                            ReceiptClass::Exact, surface, "one boolean stands for both external read and write; both are allowed here");
                    }
                }
                (Capability::ShellExec, Effect::Ask) => {
                    ask_seen = true;
                    cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec![], ReceiptClass::Exact, surface,
                        "everything outside the enumerated allows prompts; matching commands are removed from the enumeration");
                }
                (Capability::ShellExec, Effect::Allow) => {
                    if r.pattern.is_none() {
                        cx.dropped_allow(r, surface, "an all-commands allow has no exact-command form");
                        continue;
                    }
                    let matches = enumeration.add(
                        command_selector(r.pattern.as_ref()),
                        &shell_selectors,
                        &cx.facts.exact_commands,
                        safe_token,
                    ).map_err(|_| CompileRefusal::InvalidFacts(
                        "too many exact commands for the shell rules to match within the work budget".into(),
                    ))?;
                    let n = matches.commands.len();
                    let total = matches.matching;
                    let skipped = matches.skipped_not_plain;
                    cx.push(sub, Origin::Rule, Some(Effect::Allow), r.describe(),
                        matches.commands.iter().map(|command| command_entry(command)).collect(), ReceiptClass::StricterDowngrade, surface,
                        format!("enumeration: {n} supplied exact command(s) pre-seeded ({skipped} of {total} matching skipped as not plain); everything else stays ask"));
                }
                (Capability::NetworkWeb | Capability::McpToolCall, Effect::Ask) => {
                    ask_seen = true;
                    cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec![], ReceiptClass::StricterDowngrade, surface,
                        "no grammar: the vendor prompt decides, and allows of this capability are withdrawn");
                }
                (Capability::NetworkWeb | Capability::McpToolCall | Capability::FsWriteProtected, Effect::Allow) => {
                    if ask_seen || restricted { cx.withdrawn_allow(r, surface) } else { cx.dropped_allow(r, surface, "the vendor has no grammar for this capability") }
                }
            }
        }
        if cap == Capability::FsWriteProtected {
            cx.protected_class_defaults(
                ReceiptClass::Unsupported,
                vec![],
                "the vendor has no grammar for this capability; the default is not enforced",
            );
        }
    }

    if let Some(args) = settings_args(&enumeration.into_commands(), non_ws)
        .map_err(|e| CompileRefusal::InternalInvariant(e.to_string()))?
    {
        cx.args.extend(args);
    }
    Ok(())
}
