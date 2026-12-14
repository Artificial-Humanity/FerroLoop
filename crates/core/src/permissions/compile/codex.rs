//! Codex (spec §1 and §2, "Codex"). Posture splits across two native axes, kept split:
//! `approval_policy` (`-a`) and `sandbox_mode` (`-s`). Filesystem scope uses explicit
//! `writable_roots` only when the request is exactly a directory subtree; a coarse grant
//! never satisfies a narrower policy, and `danger-full-access` is chosen only by
//! `SandboxChoice::Off`. Shell rules are execpolicy `prefix_rule` entries over argv prefixes.

use super::{Cx, exact_root, literal_prefix, prefixes_overlap, safe_token, surface_of};
use crate::permissions::facts::{ProvenFact, Surface};
use crate::permissions::plan::{
    CompileRefusal, ConfigTarget, NativeFile, NativeFormat, Origin, ReceiptClass, ReceiptSubject,
};
use crate::permissions::policy::{
    AutoApproval, Capability, Effect, Pattern, Posture, Rule, SandboxChoice,
};
use ferrohost_codex_permission_syntax::{
    ApprovalPolicy, ApprovalReviewer, ExecpolicyFidelity, ExecpolicyIntent, ExecpolicyPattern,
    ExecpolicyTranslation, FULL_DISK_READ_OVERRIDE, FilesystemReceipt, FilesystemRestriction,
    LaunchAxes, SandboxMode, WebControlUpdate, WebFidelity, WebRuleIntent, WebRuleTranslation,
    WebSearch, WorkspaceWrite, render_execpolicy_rules, render_project_config,
    translate_execpolicy_rule, translate_web_rule,
};
use std::collections::BTreeSet;

/// The receipt note of the canonical external-write default on a hosted Codex launch
/// ([`crate::permissions::VendorFacts::remote_app_server`]) in the workspace-write sandbox. The
/// shared app-server sets the thread's extra writable roots (Codex 0.172.0 sends no workspace
/// roots from a `--remote` client), and FerroLoop does not know them, so the default is not
/// enforced: writes inside those roots run without a prompt (#697). The catalog keys its hosted
/// Codex sentence off this note.
pub const CODEX_HOSTED_WRITABLE_ROOTS_NOTE: &str = "hosted Codex: the shared app-server sets the extra writable roots, which FerroLoop does not know; writes inside them are not gated, writes elsewhere outside the workspace escalate to a prompt";

fn push_filesystem_rule(
    cx: &mut Cx<'_>,
    rule: &Rule,
    class: ReceiptClass,
    receipt: FilesystemReceipt<'_>,
) {
    let capability = rule.capability;
    let (native, note) = receipt.render();
    cx.push(
        ReceiptSubject::Capability(capability),
        Origin::Rule,
        Some(rule.effect),
        rule.describe(),
        native,
        class,
        surface_of(capability),
        note,
    );
}

fn protected_write_default(mode: SandboxMode) -> (ReceiptClass, FilesystemReceipt<'static>) {
    if mode == SandboxMode::ReadOnly {
        (
            ReceiptClass::StricterDowngrade,
            FilesystemReceipt::ProtectedWriteReadOnly,
        )
    } else {
        (
            ReceiptClass::Unsupported,
            FilesystemReceipt::ProtectedWriteDefaultUnsupported,
        )
    }
}

pub(super) fn compile(cx: &mut Cx) -> Result<(), CompileRefusal> {
    let vendor = cx.vendor;
    let posture = cx.policy.posture;
    let off = cx.policy.sandbox == SandboxChoice::Off;

    // 1. Approval axis.
    if cx.axes_only && posture == Posture::Ask {
        return Err(CompileRefusal::PostureNotEnforceable {
            vendor,
            posture,
            reason: "the interactive CLI no longer accepts approval untrusted; choose accept-edits, auto or plan".into(),
        });
    }
    let (requested_approval, approval_class, approval_note) = match posture {
        Posture::Ask => (
            ApprovalPolicy::Untrusted,
            ReceiptClass::Exact,
            "ask for everything not known safe",
        ),
        Posture::AcceptEdits => (
            ApprovalPolicy::OnRequest,
            ReceiptClass::Exact,
            "edits run in the workspace sandbox; the model asks to escalate",
        ),
        Posture::Auto => match cx.auto_approval {
            AutoApproval::VendorReviewer => (
                ApprovalPolicy::OnRequest,
                ReceiptClass::Exact,
                "automatic approval review in the workspace-write sandbox (auto_approval=vendor-reviewer)",
            ),
            AutoApproval::AskHuman | AutoApproval::Native => (
                ApprovalPolicy::OnRequest,
                ReceiptClass::StricterDowngrade,
                "automatic review is off (auto_approval=ask-human): approval requests ask a human",
            ),
        },
        Posture::Plan => (
            ApprovalPolicy::OnRequest,
            ReceiptClass::Exact,
            "read-only sandbox; escalation asks",
        ),
        Posture::Bypass => (
            ApprovalPolicy::Never,
            ReceiptClass::Exact,
            "never is no-prompt, not a sandbox bypass",
        ),
    };
    let mut approval = requested_approval;
    if posture == Posture::Plan && off {
        return Err(CompileRefusal::SandboxConflict {
            vendor,
            reason: "plan is enforced by the read-only sandbox, which sandbox off removes".into(),
        });
    }

    // 2. Sandbox mode: the posture's mode, tightened by rules that need it.
    let all_ws_write = cx
        .rules(Capability::FsWriteWorkspace)
        .iter()
        .all(|r| r.effect == Effect::Allow)
        && cx
            .rules(Capability::FsWriteWorkspace)
            .iter()
            .any(|r| r.pattern.is_none());
    let mut mode = match (off, posture) {
        (true, _) => SandboxMode::DangerFullAccess,
        (false, Posture::Plan) => SandboxMode::ReadOnly,
        (false, Posture::AcceptEdits | Posture::Auto | Posture::Bypass) => {
            SandboxMode::WorkspaceWrite
        }
        (false, Posture::Ask) => {
            if all_ws_write {
                SandboxMode::WorkspaceWrite
            } else {
                SandboxMode::ReadOnly
            }
        }
    };
    let mut mode_notes: Vec<String> = Vec::new();
    let write_restrictions: Vec<Rule> =
        [Capability::FsWriteWorkspace, Capability::FsWriteProtected]
            .iter()
            .flat_map(|c| cx.rules(*c))
            .filter(|r| r.effect != Effect::Allow)
            .collect();
    if let Some(r) = write_restrictions.first() {
        if mode == SandboxMode::DangerFullAccess {
            return Err(if r.effect == Effect::Deny {
                cx.refuse_deny(
                    r,
                    "sandbox off (danger-full-access) leaves no boundary to enforce it",
                )
            } else {
                CompileRefusal::UnenforceableAsk {
                    vendor,
                    rule: r.describe(),
                    reason: "with the sandbox off no write is ever escalated, so the ask would run"
                        .into(),
                }
            });
        }
        if mode != SandboxMode::ReadOnly {
            mode = SandboxMode::ReadOnly;
            mode_notes.push(
                "a write restriction the workspace-write sandbox cannot scope: the read-only sandbox (stricter) is used".into(),
            );
        }
    }

    // Hosted Codex (#697): a `--remote` client of the shared app-server sends no workspace roots;
    // the server sets the extra writable roots of a workspace-write thread, and FerroLoop does
    // not know them. The read-only sandbox writes nowhere, so only workspace-write is affected.
    let hosted_roots = cx.facts.remote_app_server && mode == SandboxMode::WorkspaceWrite;
    // `workspace-write` keeps `/tmp` and `$TMPDIR` writable by default; an external write
    // restriction (deny or ask) would be silently open there unless both are excluded.
    let exclude_tmp = mode == SandboxMode::WorkspaceWrite
        && cx
            .rules(Capability::FsWriteExternal)
            .iter()
            .any(|r| r.effect != Effect::Allow);
    let mut roots: Vec<String> = Vec::new();
    let mut net_access = false;
    let mut search = WebSearch::default();
    let mut read_all = false;
    let mut prefix_lines: Vec<String> = Vec::new();
    let mut disabled_mcp: BTreeSet<String> = BTreeSet::new();

    // 3. Capabilities.
    if !cx.axes_only {
        for cap in Capability::ALL {
            let rules = cx.rules(cap);
            let surface = surface_of(cap);
            let sub = ReceiptSubject::Capability(cap);
            if rules.is_empty() {
                if cx.policy.posture == Posture::Bypass {
                    continue;
                }
                match cap {
                Capability::FsReadWorkspace => {
                    let (native, note) = FilesystemReceipt::WorkspaceReadDefault.render();
                    cx.default_line(cap, surface, native, ReceiptClass::Unsupported, note);
                }
                Capability::FsWriteProtected => {
                    let (class, receipt) = protected_write_default(mode);
                    let (native, note) = receipt.render();
                    cx.default_line(cap, surface, native, class, note);
                }
                Capability::McpToolCall => cx.default_line(cap, surface, vec![], ReceiptClass::Unsupported,
                    "MCP calls are not gated by compiled rules"),
                Capability::NetworkWeb if mode == SandboxMode::DangerFullAccess => cx.default_line(cap, surface,
                    vec![], ReceiptClass::Unsupported,
                    "sandbox off (danger-full-access) leaves the network open; the default is not enforced"),
                Capability::NetworkWeb => cx.default_line(cap, surface,
                    vec!["network off".to_owned()], ReceiptClass::StricterDowngrade,
                    "the sandbox network is off (and enabled only by an allow): an ask becomes blocked, escalation prompts"),
                Capability::FsWriteExternal if hosted_roots => cx.default_line(cap, surface, vec![],
                    ReceiptClass::Unsupported, CODEX_HOSTED_WRITABLE_ROOTS_NOTE),
                Capability::FsReadExternal | Capability::FsWriteExternal | Capability::FsWriteWorkspace => {
                    let c = if mode == SandboxMode::DangerFullAccess { ReceiptClass::Unsupported } else { ReceiptClass::Exact };
                    let (native, note) = FilesystemReceipt::SandboxScopeDefault.render();
                    cx.default_line(cap, surface, native, c, note);
                }
                Capability::ShellExec => cx.default_line(cap, surface, vec![], ReceiptClass::Exact,
                    "the approval policy decides unmatched commands"),
            }
                continue;
            }
            let restricted = rules.iter().any(|r| r.effect != Effect::Allow);
            match cap {
                Capability::FsReadWorkspace => {
                    for r in &rules {
                        match r.effect {
                            Effect::Deny => {
                                return Err(cx.refuse_deny(
                                    r,
                                    "the sandbox cannot hide workspace files from reads",
                                ));
                            }
                            Effect::Ask => {
                                return Err(CompileRefusal::UnenforceableAsk {
                                    vendor,
                                    rule: r.describe(),
                                    reason:
                                        "workspace reads are never prompted, so the ask would run"
                                            .into(),
                                });
                            }
                            Effect::Allow if r.pattern.is_none() => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::Exact,
                                FilesystemReceipt::WorkspaceReadBroad,
                            ),
                            Effect::Allow => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::Unsupported,
                                FilesystemReceipt::WorkspaceReadScoped,
                            ),
                        }
                    }
                }
                Capability::FsReadExternal => {
                    for r in &rules {
                        match r.effect {
                            Effect::Deny | Effect::Ask if mode == SandboxMode::DangerFullAccess => {
                                return Err(if r.effect == Effect::Deny {
                                    cx.refuse_deny(r, "sandbox off reads the whole disk")
                                } else {
                                    CompileRefusal::UnenforceableAsk {
                                        vendor,
                                        rule: r.describe(),
                                        reason: "sandbox off reads the whole disk".into(),
                                    }
                                });
                            }
                            Effect::Deny => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::StricterDowngrade,
                                FilesystemReceipt::ExternalReadBlocked(FilesystemRestriction::Deny),
                            ),
                            Effect::Ask => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::StricterDowngrade,
                                FilesystemReceipt::ExternalReadBlocked(FilesystemRestriction::Ask),
                            ),
                            Effect::Allow if restricted => cx.withdrawn_allow(r, surface),
                            Effect::Allow if r.pattern.is_none() => {
                                let sandbox_off = mode == SandboxMode::DangerFullAccess;
                                if !sandbox_off {
                                    read_all = true;
                                }
                                push_filesystem_rule(
                                    cx,
                                    r,
                                    ReceiptClass::Exact,
                                    FilesystemReceipt::ExternalReadFullDisk { sandbox_off },
                                );
                            }
                            Effect::Allow => cx.dropped_allow(
                                r,
                                surface,
                                "no path-scoped read grant exists; the only grant is full-disk",
                            ),
                        }
                    }
                }
                Capability::FsWriteWorkspace => {
                    for r in &rules {
                        match r.effect {
                            Effect::Deny | Effect::Ask => {
                                let exact = r.effect == Effect::Deny && r.pattern.is_none();
                                let class = if exact {
                                    ReceiptClass::Exact
                                } else {
                                    ReceiptClass::StricterDowngrade
                                };
                                push_filesystem_rule(
                                    cx,
                                    r,
                                    class,
                                    FilesystemReceipt::WorkspaceWriteBlocked { broad_deny: exact },
                                );
                            }
                            Effect::Allow if restricted => cx.withdrawn_allow(r, surface),
                            Effect::Allow
                                if r.pattern.is_none() && mode != SandboxMode::ReadOnly =>
                            {
                                push_filesystem_rule(
                                    cx,
                                    r,
                                    ReceiptClass::Exact,
                                    FilesystemReceipt::WorkspaceWriteAllowed(mode),
                                );
                            }
                            Effect::Allow if r.pattern.is_none() => cx.dropped_allow(
                                r,
                                surface,
                                "the read-only sandbox this policy needs does not write",
                            ),
                            Effect::Allow => cx.dropped_allow(
                                r,
                                surface,
                                "workspace-write grants the whole workspace, wider than the path",
                            ),
                        }
                    }
                }
                Capability::FsWriteProtected => {
                    for r in &rules {
                        if r.effect == Effect::Allow {
                            cx.dropped_allow(
                                r,
                                surface,
                                "the vendor has no protected-path concept",
                            );
                        } else {
                            push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::StricterDowngrade,
                                FilesystemReceipt::ProtectedWriteReadOnly,
                            );
                        }
                    }
                    let (class, receipt) = protected_write_default(mode);
                    let (native, note) = receipt.render();
                    cx.protected_class_defaults(class, native, note);
                }
                Capability::FsWriteExternal => {
                    let blocks: Vec<Option<Vec<String>>> = rules
                        .iter()
                        .filter(|r| r.effect != Effect::Allow)
                        .map(|r| match &r.pattern {
                            Some(Pattern::AbsPathGlob { glob }) => Some(
                                literal_prefix(glob)
                                    .iter()
                                    .map(|s| (*s).to_owned())
                                    .collect(),
                            ),
                            _ => None,
                        })
                        .collect();
                    for r in &rules {
                        match r.effect {
                            Effect::Deny | Effect::Ask if mode == SandboxMode::DangerFullAccess => {
                                return Err(if r.effect == Effect::Deny {
                                    cx.refuse_deny(r, "sandbox off writes anywhere")
                                } else {
                                    CompileRefusal::UnenforceableAsk {
                                        vendor,
                                        rule: r.describe(),
                                        reason: "sandbox off writes anywhere".into(),
                                    }
                                });
                            }
                            // Hosted Codex (#697): the shared app-server's extra writable roots are
                            // unknown here, so a deny or ask could be open inside them: fail closed.
                            Effect::Deny | Effect::Ask if hosted_roots => {
                                let reason = "hosted Codex (a `--remote` client of the shared app-server): the server sets the extra writable roots, which FerroLoop cannot see or exclude, so writes inside them would run unchecked";
                                return Err(if r.effect == Effect::Deny {
                                    cx.refuse_deny(r, reason)
                                } else {
                                    CompileRefusal::UnenforceableAsk {
                                        vendor,
                                        rule: r.describe(),
                                        reason: reason.into(),
                                    }
                                });
                            }
                            Effect::Deny => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::Exact,
                                FilesystemReceipt::ExternalWriteBlocked {
                                    restriction: FilesystemRestriction::Deny,
                                    exclude_tmp,
                                },
                            ),
                            Effect::Ask => push_filesystem_rule(
                                cx,
                                r,
                                ReceiptClass::StricterDowngrade,
                                FilesystemReceipt::ExternalWriteBlocked {
                                    restriction: FilesystemRestriction::Ask,
                                    exclude_tmp,
                                },
                            ),
                            Effect::Allow => {
                                if mode == SandboxMode::DangerFullAccess {
                                    push_filesystem_rule(
                                        cx,
                                        r,
                                        ReceiptClass::Exact,
                                        FilesystemReceipt::ExternalWriteUnrestricted,
                                    );
                                    continue;
                                }
                                let Some(Pattern::AbsPathGlob { glob }) = &r.pattern else {
                                    cx.dropped_allow(r, surface, "every external path would need danger-full-access, which only sandbox off selects");
                                    continue;
                                };
                                let Some(root) = exact_root(glob) else {
                                    cx.dropped_allow(r, surface, "writable roots are directory subtrees; this glob is not one");
                                    continue;
                                };
                                if mode != SandboxMode::WorkspaceWrite {
                                    cx.dropped_allow(r, surface, "writable roots need the workspace-write sandbox, which this policy does not select");
                                    continue;
                                }
                                let lit = literal_prefix(&root);
                                let clash = blocks.iter().any(|b| match b {
                                    None => true,
                                    Some(p) => prefixes_overlap(
                                        &lit,
                                        &p.iter().map(String::as_str).collect::<Vec<_>>(),
                                    ),
                                });
                                if clash {
                                    cx.withdrawn_allow(r, surface);
                                    continue;
                                }
                                roots.push(root.clone());
                                push_filesystem_rule(
                                    cx,
                                    r,
                                    ReceiptClass::Exact,
                                    FilesystemReceipt::WritableRoot(&root),
                                );
                            }
                        }
                    }
                    // Hosted Codex (#697): with only allows named, the rest of the external paths
                    // fall to the canonical ask, which the server's unknown roots leave ungated.
                    if hosted_roots && !restricted {
                        cx.default_line(
                            cap,
                            surface,
                            vec![],
                            ReceiptClass::Unsupported,
                            CODEX_HOSTED_WRITABLE_ROOTS_NOTE,
                        );
                    }
                }
                Capability::ShellExec => {
                    let mut ask_unsupported = false;
                    for r in &rules {
                        if r.effect == Effect::Allow && ask_unsupported {
                            cx.withdrawn_allow(r, surface);
                            continue;
                        }
                        let intent = match r.effect {
                            Effect::Allow => ExecpolicyIntent::Allow,
                            Effect::Ask => ExecpolicyIntent::Ask,
                            Effect::Deny => ExecpolicyIntent::Deny,
                        };
                        let pattern = match &r.pattern {
                            Some(Pattern::ArgvPrefix { argv }) => {
                                ExecpolicyPattern::ArgvPrefix(argv)
                            }
                            Some(Pattern::ShellGlob { glob }) => ExecpolicyPattern::ShellGlob(glob),
                            _ => ExecpolicyPattern::Any,
                        };
                        let keeps_sandbox = cx.proves(&ProvenFact::ExecpolicyAllowKeepsSandbox);
                        match translate_execpolicy_rule(
                            intent,
                            pattern,
                            mode,
                            keeps_sandbox,
                            safe_token,
                        ) {
                            ExecpolicyTranslation::Rendered {
                                line,
                                fidelity,
                                note,
                            } => {
                                let class = match fidelity {
                                    ExecpolicyFidelity::Exact => ReceiptClass::Exact,
                                    ExecpolicyFidelity::Stricter => ReceiptClass::StricterDowngrade,
                                };
                                prefix_lines.push(line.clone());
                                cx.push(
                                    sub,
                                    Origin::Rule,
                                    Some(r.effect),
                                    r.describe(),
                                    vec![line],
                                    class,
                                    surface,
                                    note,
                                );
                            }
                            ExecpolicyTranslation::DroppedAllow(reason) => {
                                cx.dropped_allow(r, surface, reason)
                            }
                            ExecpolicyTranslation::UnsupportedDeny(reason) => {
                                return Err(cx.refuse_deny(r, reason));
                            }
                            ExecpolicyTranslation::UnsupportedAsk => {
                                ask_unsupported = true;
                                if approval != ApprovalPolicy::Never {
                                    approval = ApprovalPolicy::Untrusted;
                                }
                                cx.push(sub, Origin::Rule, Some(Effect::Ask), r.describe(), vec![ApprovalPolicy::Untrusted.receipt()], ReceiptClass::StricterDowngrade, surface,
                                    "no prompt rule form: the approval policy is tightened to untrusted and allows of shell are withdrawn");
                            }
                        }
                    }
                }
                Capability::NetworkWeb => {
                    if restricted && mode == SandboxMode::DangerFullAccess {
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
                                reason: "sandbox off leaves the network open".into(),
                            }
                        });
                    }
                    let mut open_scoped_net = false;
                    for r in &rules {
                        if r.effect == Effect::Allow && restricted {
                            cx.withdrawn_allow(r, surface);
                            continue;
                        }
                        let broad = r.pattern.is_none();
                        let intent = match r.effect {
                            Effect::Deny => WebRuleIntent::Deny { broad },
                            Effect::Ask => WebRuleIntent::Ask,
                            Effect::Allow => WebRuleIntent::Allow { broad },
                        };
                        match translate_web_rule(intent, mode, cx.facts.remote_app_server) {
                            WebRuleTranslation::DropAllow(reason) => {
                                cx.dropped_allow(r, surface, reason);
                            }
                            WebRuleTranslation::Report {
                                legs,
                                controls,
                                open_scoped,
                            } => {
                                match controls {
                                    WebControlUpdate::Keep => {}
                                    WebControlUpdate::DisableSearch => search = WebSearch::Disabled,
                                    WebControlUpdate::OpenNetworkAndEnableSearch => {
                                        net_access = true;
                                        search = WebSearch::Live;
                                    }
                                }
                                open_scoped_net |= open_scoped;
                                let requested = r.describe();
                                for leg in legs {
                                    let class = match leg.fidelity {
                                        WebFidelity::Exact => ReceiptClass::Exact,
                                        WebFidelity::Stricter => ReceiptClass::StricterDowngrade,
                                        WebFidelity::Unsupported => ReceiptClass::Unsupported,
                                    };
                                    cx.push(
                                        sub,
                                        Origin::Rule,
                                        Some(r.effect),
                                        format!("{requested} [{}]", leg.name),
                                        leg.native.iter().map(|arg| (*arg).to_owned()).collect(),
                                        class,
                                        surface,
                                        leg.note,
                                    );
                                }
                            }
                        }
                    }
                    if open_scoped_net && posture != Posture::Bypass {
                        cx.default_line(cap, surface, vec![], ReceiptClass::Unsupported,
                        "sandbox off leaves the network open; the ask default for every other host is not enforced");
                    }
                }
                Capability::McpToolCall => {
                    for r in &rules {
                        match r.effect {
                        Effect::Deny => {
                            let proven = cx.proves(&ProvenFact::HardDeny(Capability::McpToolCall));
                            match (&r.pattern, proven) {
                                (Some(Pattern::Mcp { server, tool }), true) => {
                                    disabled_mcp.insert(server.clone());
                                    cx.push(sub, Origin::Rule, Some(Effect::Deny), r.describe(),
                                        vec![format!("mcp_servers.{server}.enabled=false")],
                                        if tool.is_none() { ReceiptClass::Exact } else { ReceiptClass::StricterDowngrade }, surface,
                                        if tool.is_none() { "server disabled (disablement proven by the facts)" } else { "the whole server is disabled to deny one tool (stricter)" });
                                }
                                _ => return Err(cx.refuse_deny(r, "per-tool controls exist for app/connector tools only (AppToolConfig); arbitrary MCP servers have no proven native deny")),
                            }
                        }
                        Effect::Ask => return Err(CompileRefusal::UnenforceableAsk {
                            vendor, rule: r.describe(),
                            reason: "no proven MCP prompt control: the approval policy does not gate arbitrary MCP servers, so the ask would run".into() }),
                        Effect::Allow => cx.dropped_allow(r, surface, "per-tool approval config covers app/connector tools, not arbitrary MCP servers"),
                    }
                    }
                }
            }
        }
    }

    // 4. Emit.
    let posture_requested = if posture == Posture::Auto {
        format!("posture Auto (auto_approval={})", cx.auto_approval.as_str())
    } else {
        format!("posture {posture:?}")
    };
    let reviewer = match (posture, cx.auto_approval) {
        (Posture::Auto, AutoApproval::VendorReviewer) => ApprovalReviewer::Vendor,
        (Posture::Auto, AutoApproval::AskHuman) => ApprovalReviewer::Human,
        _ => ApprovalReviewer::Inherit,
    };
    let sandbox_requested = format!("sandbox {}", if off { "off" } else { "vendor-default" });
    match LaunchAxes::render(approval, mode, reviewer) {
        LaunchAxes::ApproveForMe(combined) => {
            let combined = Vec::from(combined.map(str::to_owned));
            cx.args.extend(combined.iter().cloned());
            cx.push(
                ReceiptSubject::Posture,
                Origin::Axis,
                None,
                posture_requested,
                combined.clone(),
                ReceiptClass::Exact,
                Surface::Posture,
                approval_note,
            );
            cx.push(
                ReceiptSubject::Sandbox,
                Origin::Axis,
                None,
                sandbox_requested,
                combined,
                ReceiptClass::Exact,
                Surface::Sandbox,
                if mode_notes.is_empty() {
                    "workspace-write sandbox implied by --approve-for-me".to_owned()
                } else {
                    mode_notes.join("; ")
                },
            );
        }
        LaunchAxes::Explicit {
            approval: approval_args,
            sandbox: sandbox_args,
            reviewer: reviewer_args,
        } => {
            let approval_args = Vec::from(approval_args.map(str::to_owned));
            cx.args.extend(approval_args.iter().cloned());
            let mut note = approval_note.to_owned();
            let mut aclass = approval_class;
            if reviewer == ApprovalReviewer::Vendor && mode != SandboxMode::WorkspaceWrite {
                aclass = ReceiptClass::StricterDowngrade;
                note = format!(
                    "--approve-for-me requires the workspace-write sandbox; downgraded to -a {} to preserve -s {} (auto_approval=vendor-reviewer)",
                    approval.as_str(),
                    mode.as_str()
                );
            }
            if approval != requested_approval {
                aclass = ReceiptClass::StricterDowngrade;
                note = format!("{note}; tightened by a shell ask");
            }
            cx.push(
                ReceiptSubject::Posture,
                Origin::Axis,
                None,
                posture_requested,
                approval_args,
                aclass,
                Surface::Posture,
                note,
            );

            let sandbox_args = Vec::from(sandbox_args.map(str::to_owned));
            cx.args.extend(sandbox_args.iter().cloned());
            cx.push(
                ReceiptSubject::Sandbox,
                Origin::Axis,
                None,
                sandbox_requested,
                sandbox_args,
                ReceiptClass::Exact,
                Surface::Sandbox,
                if mode_notes.is_empty() {
                    "explicit sandbox_mode; no vendor default is relied on".to_owned()
                } else {
                    mode_notes.join("; ")
                },
            );
            if let Some(reviewer_args) = reviewer_args {
                let reviewer_args = Vec::from(reviewer_args.map(str::to_owned));
                cx.args.extend(reviewer_args.iter().cloned());
                cx.push(
                    ReceiptSubject::ApprovalReviewer,
                    Origin::Axis,
                    None,
                    "approval reviewer: human".to_owned(),
                    reviewer_args,
                    ReceiptClass::Exact,
                    Surface::Posture,
                    "explicit Codex reviewer for eligible approval requests",
                );
            }
        }
    }
    if read_all {
        cx.args
            .extend(["-c".to_owned(), FULL_DISK_READ_OVERRIDE.to_owned()]);
    }
    cx.args.extend(search.launch_arg().map(str::to_owned));
    if cx.axes_only {
        return Ok(());
    }

    prefix_lines.sort();
    prefix_lines.dedup();
    if let Some(content) = render_execpolicy_rules(&prefix_lines) {
        cx.files.push(NativeFile {
            target: ConfigTarget::CodexRules,
            format: NativeFormat::Starlark,
            content,
        });
    }
    let workspace_write = if mode == SandboxMode::WorkspaceWrite {
        roots.sort();
        roots.dedup();
        // A local launch always writes the list: an explicit empty list clears roots from the
        // user's config file, while an omitted key keeps them. A hosted (`--remote`) launch omits
        // an empty list: Codex refuses any `writable_roots` override there, and the server sets
        // the roots (#697). A nonempty list on a hosted launch is still written, so
        // `compile_launch` refuses it before spawn.
        let writable_roots =
            (!roots.is_empty() || !cx.facts.remote_app_server).then_some(roots.as_slice());
        Some(WorkspaceWrite {
            network_access: net_access,
            writable_roots,
            exclude_tmp,
        })
    } else {
        None
    };
    if let Some(content) = render_project_config(
        search.config_value(),
        workspace_write,
        disabled_mcp.iter().map(String::as_str),
    ) {
        cx.files.push(NativeFile {
            target: ConfigTarget::CodexConfig,
            format: NativeFormat::Toml,
            content,
        });
    }
    Ok(())
}
