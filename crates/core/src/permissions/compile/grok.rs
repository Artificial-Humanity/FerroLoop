//! Compile the policy choices for Grok Build. The native renderer supplies the launch syntax.

use super::claude::compile_rules;
use super::{Cx, Entries, exact_root};
use crate::permissions::facts::Surface;
use crate::permissions::plan::{CompileRefusal, Origin, ReceiptClass, ReceiptSubject};
use crate::permissions::policy::{Capability, Effect, Pattern, Posture, SandboxChoice};
use ferrohost_grok_permission_syntax::{
    DISABLE_WEB_SEARCH, PermissionMode, add_dir_args, rule_args, sandbox_args,
};

pub(super) fn compile(cx: &mut Cx) -> Result<(), CompileRefusal> {
    let posture = cx.policy.posture;
    let mode = match posture {
        Posture::Ask => PermissionMode::Default,
        Posture::AcceptEdits => PermissionMode::AcceptEdits,
        Posture::Auto => PermissionMode::Auto,
        Posture::Plan => PermissionMode::Plan,
        Posture::Bypass => PermissionMode::BypassPermissions,
    };
    let args = Vec::from(mode.args());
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
        "launch flag; the TUI can switch mode inside the Claude-shaped set",
    );
    match (cx.policy.sandbox, cx.facts.sandbox_profile.clone()) {
        (SandboxChoice::VendorDefault, Some(p)) => {
            let a = Vec::from(sandbox_args(p));
            cx.args.extend(a.iter().cloned());
            cx.push(
                ReceiptSubject::Sandbox,
                Origin::Axis,
                None,
                "sandbox vendor-default".to_owned(),
                a,
                ReceiptClass::Exact,
                Surface::Sandbox,
                "the caller-verified profile; the sandbox is a separate axis from the rules",
            );
        }
        (SandboxChoice::VendorDefault, None) => cx.push(
            ReceiptSubject::Sandbox,
            Origin::Axis,
            None,
            "sandbox vendor-default".to_owned(),
            Vec::new(),
            ReceiptClass::Exact,
            Surface::Sandbox,
            "no profile named in the facts; the vendor default stands",
        ),
        (SandboxChoice::Off, _) => cx.push(
            ReceiptSubject::Sandbox,
            Origin::Axis,
            None,
            "sandbox off".to_owned(),
            Vec::new(),
            ReceiptClass::Unsupported,
            Surface::Sandbox,
            "no flag turns a sandbox off; nothing emitted",
        ),
    }
    if cx.axes_only {
        return Ok(());
    }
    let mut e = Entries::default();
    compile_rules(cx, &mut e, true)?;
    e.sort_dedup();
    cx.args.extend(rule_args(e.deny, e.allow));
    // Pattern-less network deny: the hard switch, besides the WebFetch/WebSearch rules.
    let net_off = cx
        .rules(Capability::NetworkWeb)
        .iter()
        .any(|r| r.effect == Effect::Deny && r.pattern.is_none());
    if net_off && posture != Posture::Bypass {
        cx.args.push(DISABLE_WEB_SEARCH.to_owned());
        cx.push(
            ReceiptSubject::Capability(Capability::NetworkWeb),
            Origin::Rule,
            Some(Effect::Deny),
            "deny network_web (web search hard off)".to_owned(),
            vec![DISABLE_WEB_SEARCH.to_owned()],
            ReceiptClass::Exact,
            Surface::NetworkRule,
            "hard off for the search tool; fetches are denied by the rules above",
        );
    }
    // A launch root grants read and write. Both must be allowed, with no external
    // restrictions or withdrawn ask group.
    let ext_free = [Capability::FsReadExternal, Capability::FsWriteExternal]
        .iter()
        .all(|c| {
            !cx.forced_withdraw.contains(c)
                && cx.rules(*c).iter().all(|r| r.effect == Effect::Allow)
        });
    if ext_free {
        let roots = |cap| -> Vec<String> {
            cx.rules(cap)
                .iter()
                .filter_map(|r| match &r.pattern {
                    Some(Pattern::AbsPathGlob { glob }) => exact_root(glob),
                    _ => None,
                })
                .collect()
        };
        let reads = roots(Capability::FsReadExternal);
        let mut both: Vec<String> = roots(Capability::FsWriteExternal)
            .into_iter()
            .filter(|r| reads.contains(r))
            .collect();
        both.sort();
        both.dedup();
        for r in both {
            let requested = format!("allow fs_read_external+fs_write_external root {r}");
            let args = Vec::from(add_dir_args(r));
            cx.args.extend(args.iter().cloned());
            cx.push(
                ReceiptSubject::Capability(Capability::FsWriteExternal),
                Origin::Rule,
                Some(Effect::Allow),
                requested,
                args,
                ReceiptClass::Exact,
                Surface::FsRule,
                "a launch root grants read and write together; emitted only where both are allowed",
            );
        }
    }
    Ok(())
}
