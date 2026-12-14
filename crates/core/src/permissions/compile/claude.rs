//! Claude Code (spec §1 and §2, "Claude Code"): `--permission-mode`, and
//! `permissions.{allow,deny,ask}` in project-local settings. Grok reuses the rule syntax.

use super::{Cx, Entries, Translation, safe_token, surface_of};
use crate::permissions::facts::{Surface, Vendor};
use crate::permissions::plan::{
    CompileRefusal, ConfigTarget, NativeFile, NativeFormat, Origin, ReceiptClass, ReceiptSubject,
};
use crate::permissions::policy::{
    Capability, Effect, PathClass, Pattern, Posture, Rule, SandboxChoice,
};
use ferrohost_claude_settings_syntax::{self as claude_syntax, PermissionMode};
use ferrohost_grok_permission_syntax as grok_syntax;
use ferrohost_tool_permission_syntax as native_syntax;

fn protected_path(class: PathClass) -> native_syntax::ProtectedPath {
    match class {
        PathClass::Settings => native_syntax::ProtectedPath::Settings,
        PathClass::Git => native_syntax::ProtectedPath::Git,
        PathClass::ToolConfig => native_syntax::ProtectedPath::ToolConfig,
    }
}

/// Project one canonical rule into the shared native grammar.
fn translate(vendor: Vendor, rule: &Rule) -> Translation {
    use native_syntax::{FileAccess, Rule as NativeRule};

    let effect = if rule.effect == Effect::Allow {
        native_syntax::Effect::Allow
    } else {
        native_syntax::Effect::Restrict
    };
    let protected_paths;
    let request = match (rule.capability, &rule.pattern) {
        (cap @ (Capability::FsReadWorkspace | Capability::FsWriteWorkspace), pattern) => {
            let access = if cap == Capability::FsReadWorkspace {
                FileAccess::Read
            } else {
                FileAccess::Write
            };
            let glob = match pattern {
                Some(Pattern::PathGlob { glob }) => Some(glob.as_str()),
                _ => None,
            };
            NativeRule::WorkspaceFile(access, glob)
        }
        (cap @ (Capability::FsReadExternal | Capability::FsWriteExternal), pattern) => {
            let access = if cap == Capability::FsReadExternal {
                FileAccess::Read
            } else {
                FileAccess::Write
            };
            let glob = match pattern {
                Some(Pattern::AbsPathGlob { glob }) => Some(glob.as_str()),
                _ => None,
            };
            NativeRule::ExternalFile(access, glob)
        }
        (Capability::FsWriteProtected, pattern) => {
            let classes = match pattern {
                Some(Pattern::PathClass { class }) => std::slice::from_ref(class),
                _ => &PathClass::ALL,
            };
            protected_paths = classes
                .iter()
                .copied()
                .map(protected_path)
                .collect::<Vec<_>>();
            NativeRule::ProtectedWrite(&protected_paths)
        }
        (Capability::ShellExec, None) => NativeRule::ShellTool,
        (Capability::ShellExec, Some(Pattern::ArgvPrefix { argv })) => {
            let safe = argv.iter().take_while(|t| safe_token(t)).count();
            NativeRule::ShellPrefix {
                safe: &argv[..safe],
                complete: safe == argv.len(),
            }
        }
        (Capability::ShellExec, Some(Pattern::ShellGlob { glob })) => NativeRule::ShellGlob(glob),
        (Capability::NetworkWeb, None) => NativeRule::WebTools,
        (Capability::NetworkWeb, Some(Pattern::Domain { domain })) => NativeRule::WebDomain(domain),
        (Capability::ShellExec | Capability::NetworkWeb, _) => NativeRule::UnsupportedPattern,
        (Capability::McpToolCall, Some(Pattern::Mcp { server, tool })) => NativeRule::Mcp {
            server,
            tool: tool.as_deref(),
        },
        (Capability::McpToolCall, _) => NativeRule::McpWithoutTarget,
    };
    let rendered = if vendor == Vendor::Grok {
        grok_syntax::render_rule(request, effect)
    } else {
        claude_syntax::render_rule(request, effect)
    };
    match rendered {
        native_syntax::Translation::Native {
            entries,
            fidelity,
            detail,
        } => Translation::Native {
            entries,
            class: match fidelity {
                native_syntax::Fidelity::Exact => ReceiptClass::Exact,
                native_syntax::Fidelity::ToolScoped => ReceiptClass::ToolScopedEmulation,
                native_syntax::Fidelity::BroaderRestriction => ReceiptClass::StricterDowngrade,
            },
            note: detail.to_owned(),
        },
        native_syntax::Translation::Unsupported(detail) => {
            Translation::Unsupported(detail.to_owned())
        }
    }
}

/// Compiles every capability through Claude-compatible rule syntax, including the omitted
/// capabilities' defaults. `grok`: the vendor has no ask list.
pub(super) fn compile_rules(
    cx: &mut Cx,
    e: &mut Entries,
    grok: bool,
) -> Result<(), CompileRefusal> {
    let vendor = cx.vendor;
    if grok {
        // No ask list: reads are never prompted, and an ask on a write capability cannot be
        // stated, so no allow that could cover the asked path may stay (Edit and Write rules
        // of the workspace and of the protected paths overlap).
        if let Some(r) = cx
            .rules(Capability::FsReadWorkspace)
            .iter()
            .find(|r| r.effect == Effect::Ask)
        {
            return Err(CompileRefusal::UnenforceableAsk {
                vendor,
                rule: r.describe(),
                reason: "workspace reads are never prompted, so the ask would run".to_owned(),
            });
        }
        // The workspace root is not known here, so an external glob may cover the workspace
        // (and a workspace or protected path may sit under an external glob): the overlap
        // cannot be ruled out, so every capability of the group is withdrawn.
        let asked = |caps: &[Capability], cx: &Cx| {
            caps.iter()
                .any(|c| cx.rules(*c).iter().any(|r| r.effect == Effect::Ask))
        };
        let writes = [
            Capability::FsWriteWorkspace,
            Capability::FsWriteProtected,
            Capability::FsWriteExternal,
        ];
        let reads = [Capability::FsReadWorkspace, Capability::FsReadExternal];
        if asked(&writes, cx) {
            cx.forced_withdraw.extend(writes);
        }
        if asked(&reads, cx) {
            cx.forced_withdraw.extend(reads);
        }
    }
    for cap in Capability::ALL {
        if cx.rules(cap).is_empty() {
            continue;
        }
        cx.drive(cap, surface_of(cap), e, &|r| {
            if grok && r.effect == Effect::Ask {
                Translation::Unsupported("--allow/--deny have no ask form".to_owned())
            } else {
                translate(vendor, r)
            }
        })?;
    }
    if cx.policy.posture == Posture::Bypass {
        return Ok(());
    }
    // The protected default: deny every class no rule names.
    // A class is covered by a rule that is at least as strict as the default, or that the
    // vendor can honour: an ask that cannot be stated falls back to the default deny.
    let forced = cx.forced_withdraw.contains(&Capability::FsWriteProtected);
    let covered: Vec<Option<PathClass>> = cx
        .rules(Capability::FsWriteProtected)
        .iter()
        .filter(|r| !(grok && r.effect == Effect::Ask) && !(forced && r.effect != Effect::Deny))
        .map(|r| match &r.pattern {
            Some(Pattern::PathClass { class }) => Some(*class),
            _ => None,
        })
        .collect();
    let all_covered = covered.iter().any(Option::is_none);
    for class in PathClass::ALL {
        if all_covered || covered.contains(&Some(class)) {
            continue;
        }
        let rule = Rule::new(
            Capability::FsWriteProtected,
            Effect::Deny,
            Some(Pattern::PathClass { class }),
        );
        if let Translation::Native {
            entries,
            class: rc,
            note,
        } = translate(vendor, &rule)
        {
            e.deny.extend(entries.iter().cloned());
            cx.push(
                ReceiptSubject::Capability(Capability::FsWriteProtected),
                Origin::Default,
                Some(Effect::Deny),
                format!(
                    "deny fs_write_protected class:{} (canonical default)",
                    class.as_str()
                ),
                entries,
                rc,
                Surface::ProtectedPath,
                note,
            );
        }
    }
    for cap in cx.omitted() {
        if cap == Capability::FsWriteProtected {
            continue;
        }
        cx.default_line(
            cap,
            surface_of(cap),
            Vec::new(),
            ReceiptClass::Exact,
            "no entry: the posture's native prompt path decides unmatched requests",
        );
    }
    Ok(())
}

pub(super) fn compile(cx: &mut Cx) -> Result<(), CompileRefusal> {
    let posture = cx.policy.posture;
    let mode = match posture {
        Posture::Ask => PermissionMode::Manual,
        Posture::AcceptEdits => PermissionMode::AcceptEdits,
        Posture::Auto => PermissionMode::Auto,
        Posture::Plan => PermissionMode::Plan,
        Posture::Bypass => PermissionMode::BypassPermissions,
    };
    let args = mode.args();
    let note = if posture == Posture::Bypass {
        "bypass maps to bypassPermissions and needs the launch offer"
    } else {
        "launch-fixed here; switchable in the TUI only inside the launch-offered set"
    };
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
        ReceiptClass::Exact,
        Surface::Posture,
        note,
    );
    match cx.policy.sandbox {
        SandboxChoice::VendorDefault => cx.push(
            ReceiptSubject::Sandbox,
            Origin::Axis,
            None,
            "sandbox vendor-default".to_owned(),
            Vec::new(),
            ReceiptClass::Exact,
            Surface::Sandbox,
            "no launch sandbox control is compiled; the vendor default stands",
        ),
        SandboxChoice::Off => cx.push(
            ReceiptSubject::Sandbox,
            Origin::Axis,
            None,
            "sandbox off".to_owned(),
            Vec::new(),
            ReceiptClass::Unsupported,
            Surface::Sandbox,
            "the compiler cannot switch off a sandbox the vendor config may enable; nothing emitted",
        ),
    }
    if cx.axes_only {
        return Ok(());
    }
    let mut e = Entries::default();
    compile_rules(cx, &mut e, false)?;
    e.sort_dedup();
    if let Some(content) = claude_syntax::render_permissions_settings(&e.allow, &e.ask, &e.deny)
        .map_err(CompileRefusal::InternalInvariant)?
    {
        cx.files.push(NativeFile {
            target: ConfigTarget::ClaudeSettings,
            format: NativeFormat::Json,
            content,
        });
    }
    Ok(())
}
