//! Launch permissions: what a launch asks the compiler for, and the compiled plan in a form a
//! launch can carry.
//!
//! A launch never writes the user's or the project's files: several agents of different roles
//! share one project directory (design: `docs/superpowers/specs/2026-11-13-role-based-permissions-design.md`
//! §3.2). [`compile_launch`] compiles the permission and then turns every native file of the
//! plan into per-session launch arguments:
//!
//! * Claude: the settings content becomes one `--settings <json>` argument, merged with any
//!   `--settings` argument the axes already emit, so the argv holds exactly one.
//! * Codex: each `config.toml` key becomes a `-c key=value` override, the value in TOML
//!   spelling. An execpolicy rules file has no per-session form, so the launch is refused. An
//!   `mcp_servers.<server>.…` key is refused too: Codex aborts at startup when the override names
//!   a server it does not define, which a launch cannot check. On a `codex --remote` client of
//!   the shared app-server ([`VendorFacts::remote_app_server`]) a `writable_roots` key is
//!   refused as well: Codex does not take that override from a remote client.
//! * Any other native file has no per-session form: the launch is refused.
//!
//! A file is never dropped: either it is converted or the launch is refused
//! ([`CompileRefusal::NoPerSessionForm`]). The returned plan carries no native file.
//!
//! Pure, like the compiler: no I/O, and the same inputs give the same bytes.

use super::compile::{compile, compile_axes, requires_respawn};
use super::facts::{ChangeField, Vendor, VendorFacts};
use super::plan::{
    ChangeClass, CompileRefusal, CompiledPlan, ConfigTarget, NativeFile, ReceiptSubject,
};
use super::policy::{AutoApproval, Capability, Effect, PermissionPolicy, Posture, SandboxChoice};
use ferrohost_contracts::PermissionPreset;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What a launch asks the permission compiler for.
///
/// JSON: `{"kind":"axes","posture":"auto"}` (with optional `sandbox` and `auto_approval`), or
/// `{"kind":"policy", …}` with the fields of a [`PermissionPolicy`] beside the tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LaunchPermission {
    /// Only the posture and sandbox axes; the vendor's own default rules stand. A request
    /// with no permission policy (an older client) gets this, with the vendor-default sandbox:
    /// exactly what [`super::compile_posture`] gives.
    Axes {
        posture: Posture,
        /// Absent in JSON: [`SandboxChoice::VendorDefault`].
        #[serde(
            default = "vendor_default_sandbox",
            skip_serializing_if = "is_vendor_default_sandbox"
        )]
        sandbox: SandboxChoice,
        /// `None`: the vendor's default ([`Vendor::default_auto_approval`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_approval: Option<AutoApproval>,
    },
    /// A full permission policy: posture, sandbox, rules and the unenforced-defaults choice.
    Policy(PermissionPolicy),
}

fn vendor_default_sandbox() -> SandboxChoice {
    SandboxChoice::VendorDefault
}

fn is_vendor_default_sandbox(sandbox: &SandboxChoice) -> bool {
    *sandbox == SandboxChoice::VendorDefault
}

impl LaunchPermission {
    /// The posture axis alone, with the vendor-default sandbox and auto-approval: what a launch
    /// request with no permission preset or policy asks for (an older client).
    pub fn axes(posture: Posture) -> Self {
        LaunchPermission::Axes {
            posture,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: None,
        }
    }

    /// The posture this permission launches with.
    pub fn posture(&self) -> Posture {
        match self {
            LaunchPermission::Axes { posture, .. } => *posture,
            LaunchPermission::Policy(policy) => policy.posture,
        }
    }

    /// The same permission under `posture`; the sandbox, rules and other choices stay.
    pub fn with_posture(mut self, posture: Posture) -> Self {
        match &mut self {
            LaunchPermission::Axes { posture: p, .. } => *p = posture,
            LaunchPermission::Policy(policy) => policy.posture = posture,
        }
        self
    }

    /// The explicit auto-approval choice, if any (`None`: the launcher's choice applies).
    pub fn auto_approval(&self) -> Option<AutoApproval> {
        match self {
            LaunchPermission::Axes { auto_approval, .. } => *auto_approval,
            LaunchPermission::Policy(policy) => policy.auto_approval,
        }
    }

    /// The same permission with `auto_approval` filled in where it has no explicit choice. An
    /// explicit choice stays.
    pub fn or_auto_approval(mut self, fallback: Option<AutoApproval>) -> Self {
        let slot = match &mut self {
            LaunchPermission::Axes { auto_approval, .. } => auto_approval,
            LaunchPermission::Policy(policy) => &mut policy.auto_approval,
        };
        if slot.is_none() {
            *slot = fallback;
        }
        self
    }

    /// Whether this is exactly what a request with only a posture asks for
    /// ([`Self::axes`] of that posture).
    pub fn is_posture_only(&self) -> bool {
        *self == Self::axes(self.posture())
    }

    /// The launch permission of a catalog preset, compiled as the catalog compiled it
    /// (`fl-vendor-adapters` `catalog_common::compile_preset`): a preset with a rule set is a
    /// [`LaunchPermission::Policy`] of those rules under the preset's posture, sandbox and
    /// unenforced-defaults choice; a preset with none is [`LaunchPermission::Axes`] with the
    /// preset's posture and sandbox, so the vendor's default rules stand. An explicit preset
    /// reviewer takes precedence over the launcher's choice.
    pub fn from_preset(preset: &PermissionPreset, fallback: Option<AutoApproval>) -> Self {
        use super::policy::PresetPolicy;
        let auto_approval = preset.auto_approval.or(fallback);
        match preset.rules {
            None => LaunchPermission::Axes {
                posture: preset.posture,
                sandbox: preset.sandbox,
                auto_approval,
            },
            Some(rules) => {
                let mut policy = rules.policy();
                policy.posture = preset.posture;
                policy.sandbox = preset.sandbox;
                policy.auto_approval = auto_approval;
                policy.unenforced_defaults = preset.unenforced_defaults;
                LaunchPermission::Policy(policy)
            }
        }
    }
}

/// A compiled launch permission. [`Self::plan`] holds the final per-session arguments in
/// `launch_args` and never a native file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCompile {
    pub plan: CompiledPlan,
}

impl LaunchCompile {
    /// The per-session arguments the launch adds to the vendor's argv, in order.
    pub fn args(&self) -> &[String] {
        &self.plan.launch_args
    }
}

/// Compiles `permission` for a launch of `vendor`, and turns every native file of the plan
/// into per-session arguments (see the module docs), or refuses.
///
/// [`LaunchPermission::Axes`] runs [`compile_axes`]; with the vendor-default sandbox that is
/// [`super::compile_posture`], the compile every launch runs today. [`LaunchPermission::Policy`]
/// runs the full [`compile`], after the same axes compile as a gate: a posture that a launch
/// cannot start (for example Codex `ask`, which the interactive CLI no longer accepts) is
/// refused here as it is for an axes launch, although the full compiler accepts it. The gate
/// does not see rules, so a Codex policy whose shell `ask` rule tightens the approval policy to
/// `untrusted` is refused after the full compile. A policy launch's rule fields change by
/// respawn, except Codex shell rules, which have no per-session form.
pub fn compile_launch(
    vendor: Vendor,
    facts: &VendorFacts,
    permission: &LaunchPermission,
) -> Result<LaunchCompile, CompileRefusal> {
    let plan = match permission {
        LaunchPermission::Axes {
            posture,
            sandbox,
            auto_approval,
        } => {
            let auto_approval = auto_approval.unwrap_or_else(|| vendor.default_auto_approval());
            per_session(
                compile_axes(vendor, facts, *posture, *sandbox, auto_approval)?,
                facts,
            )?
        }
        LaunchPermission::Policy(policy) => {
            let auto_approval = policy
                .auto_approval
                .unwrap_or_else(|| vendor.default_auto_approval());
            compile_axes(vendor, facts, policy.posture, policy.sandbox, auto_approval)?;
            let plan = compile(vendor, facts, policy)?;
            refuse_codex_untrusted(&plan, policy.posture)?;
            let mut plan = per_session(plan, facts)?;
            launch_change_classes(&mut plan);
            plan
        }
    };
    Ok(LaunchCompile { plan })
}

/// The reason a Codex launch with approval `untrusted` is refused; the same words as the
/// compiler's refusal of Codex posture `ask`.
const CODEX_UNTRUSTED: &str = "the interactive CLI no longer accepts approval untrusted";

/// Refuses a Codex plan that would launch with approval `untrusted`. Only posture `ask` sets it
/// on the axes, and the gate refuses that; a policy also sets it when a shell `ask` rule has no
/// prefix-rule form (no pattern, or a pure glob), which the gate does not see. The refusal names
/// that rule when the receipts show it.
fn refuse_codex_untrusted(plan: &CompiledPlan, posture: Posture) -> Result<(), CompileRefusal> {
    let untrusted = plan
        .launch_args
        .windows(2)
        .any(|w| (w[0] == "-a" || w[0] == "--ask-for-approval") && w[1] == "untrusted");
    if plan.vendor != Vendor::Codex || !untrusted {
        return Ok(());
    }
    let ask = plan.receipts.iter().find(|l| {
        l.effect == Some(Effect::Ask)
            && matches!(l.subject, ReceiptSubject::Capability(_))
            && l.native.iter().any(|n| n == "-a untrusted")
    });
    Err(match ask {
        Some(line) => CompileRefusal::UnenforceableAsk {
            vendor: plan.vendor,
            rule: line.requested.clone(),
            reason: format!(
                "{CODEX_UNTRUSTED}, and this ask has no prefix-rule form, so it would need it; \
                 give the rule an argv prefix or drop it"
            ),
        },
        None => CompileRefusal::PostureNotEnforceable {
            vendor: plan.vendor,
            posture,
            reason: format!("{CODEX_UNTRUSTED}; choose accept-edits, auto or plan"),
        },
    })
}

/// A policy launch carries its rules as launch arguments, so a rule edit needs a new process:
/// every rule field becomes `respawn`, whether or not this plan had a file. That covers a
/// `pending_next_start` field (a file write) and also a `hot` or `session` field (a proven hot
/// edit): no channel edits the arguments of a running process. A field with no per-session form
/// keeps its class: Codex shell rules load only from an execpolicy rules file. The posture and
/// sandbox fields keep their classes.
fn launch_change_classes(plan: &mut CompiledPlan) {
    for entry in &mut plan.change_classes {
        let ChangeField::Rules(capability) = entry.field else {
            continue;
        };
        let no_per_session_form =
            plan.vendor == Vendor::Codex && capability == Capability::ShellExec;
        if !no_per_session_form {
            entry.class = ChangeClass::Respawn;
        }
    }
    plan.requires_respawn = requires_respawn(&plan.change_classes, &plan.receipts);
}

/// Moves every native file of `plan` into its launch arguments, or refuses. A plan with no
/// native file is returned unchanged. The change classes are not touched here: a policy launch
/// sets them in [`launch_change_classes`]. `facts` says whether the launch is a Codex `--remote`
/// client ([`VendorFacts::remote_app_server`]), which has no per-session form for some keys.
fn per_session(
    mut plan: CompiledPlan,
    facts: &VendorFacts,
) -> Result<CompiledPlan, CompileRefusal> {
    if plan.config_files.is_empty() {
        return Ok(plan);
    }
    let vendor = plan.vendor;
    let files = std::mem::take(&mut plan.config_files);
    let mut settings: Vec<&NativeFile> = Vec::new();
    for file in &files {
        match (vendor, file.target) {
            (Vendor::Claude, ConfigTarget::ClaudeSettings) => settings.push(file),
            (Vendor::Codex, ConfigTarget::CodexConfig) => {
                let overrides = codex_overrides(vendor, file)?;
                for (key, value) in overrides {
                    refuse_mcp_server_override(vendor, file.target, &key)?;
                    refuse_remote_server_override(vendor, file.target, &key, facts)?;
                    if codex_override_keys(&plan.launch_args).any(|k| k == key) {
                        return Err(CompileRefusal::InternalInvariant(format!(
                            "`-c {key}` is set twice"
                        )));
                    }
                    plan.launch_args
                        .extend(["-c".to_owned(), format!("{key}={value}")]);
                }
            }
            (Vendor::Codex, ConfigTarget::CodexRules) => {
                return Err(CompileRefusal::NoPerSessionForm {
                    vendor,
                    target: file.target,
                    reason: "execpolicy rules load only from a rules file under the vendor home; \
                             no launch argument carries them, and a launch writes no file"
                        .to_owned(),
                });
            }
            (_, target) => {
                return Err(CompileRefusal::NoPerSessionForm {
                    vendor,
                    target,
                    reason: format!("no per-session form of this file is known for {vendor}"),
                });
            }
        }
    }
    if !settings.is_empty() {
        let contents: Vec<&str> = settings.iter().map(|f| f.content.as_str()).collect();
        claude_settings(&mut plan.launch_args, &contents)?;
    }
    Ok(plan)
}

/// Merges the inline JSON settings object `settings` into the one `--settings <json>` argument
/// of `args` (Claude launch arguments, without the executable), or adds it at the end when
/// `args` has none: the merge a launch's compiled settings get. Objects merge by key, arrays
/// gain the items they lack, and two different scalars under one key are refused (neither is
/// dropped or overwritten). Every `--settings` already in `args` must be inline JSON; any other
/// value is refused.
pub fn merge_claude_settings(args: &mut Vec<String>, settings: &str) -> Result<(), CompileRefusal> {
    claude_settings(args, &[settings])
}

/// Merges every Claude settings document (`contents`) and any `--settings` argument already in
/// `args` into one `--settings <json>` argument, at the place of the existing one or at the end.
fn claude_settings(args: &mut Vec<String>, contents: &[&str]) -> Result<(), CompileRefusal> {
    let bad = |what: String| CompileRefusal::InternalInvariant(what);
    let mut merged = Map::new();
    let mut at: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        let inline = if args[i] == "--settings" {
            let Some(value) = args.get(i + 1).cloned() else {
                return Err(bad("`--settings` without a value".to_owned()));
            };
            args.drain(i..i + 2);
            Some(value)
        } else if let Some(value) = args[i].strip_prefix("--settings=") {
            let value = value.to_owned();
            args.remove(i);
            Some(value)
        } else {
            None
        };
        match inline {
            Some(value) => {
                let object = settings_object(&value).map_err(|e| {
                    bad(format!(
                        "an existing `--settings` argument is not inline JSON settings: {e}"
                    ))
                })?;
                merge_object(&mut merged, object, "").map_err(bad)?;
                at.get_or_insert(i);
            }
            None => i += 1,
        }
    }
    for content in contents {
        let object = settings_object(content).map_err(|e| {
            bad(format!(
                "the compiled Claude settings are not a JSON object: {e}"
            ))
        })?;
        merge_object(&mut merged, object, "").map_err(bad)?;
    }
    let json = serde_json::to_string(&Value::Object(merged)).map_err(|e| bad(e.to_string()))?;
    let at = at.unwrap_or(args.len());
    args.splice(at..at, ["--settings".to_owned(), json]);
    Ok(())
}

fn settings_object(text: &str) -> Result<Map<String, Value>, String> {
    match serde_json::from_str::<Value>(text).map_err(|e| e.to_string())? {
        Value::Object(object) => Ok(object),
        _ => Err("not a JSON object".to_owned()),
    }
}

/// Deep-merges `from` into `into`: objects merge by key, arrays gain the items they lack, and
/// two different scalars under one key are an error (neither may be dropped).
fn merge_object(
    into: &mut Map<String, Value>,
    from: Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    for (key, value) in from {
        let here = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        match (into.get_mut(&key), value) {
            (None, value) => {
                into.insert(key, value);
            }
            (Some(Value::Object(a)), Value::Object(b)) => merge_object(a, b, &here)?,
            (Some(Value::Array(a)), Value::Array(b)) => {
                for item in b {
                    if !a.contains(&item) {
                        a.push(item);
                    }
                }
            }
            (Some(existing), value) if *existing == value => {}
            (Some(_), _) => return Err(format!("two settings disagree on `{here}`")),
        }
    }
    Ok(())
}

/// Refuses a `-c mcp_servers.<server>.…` override. Codex aborts at startup when such an
/// override names a server its configuration does not define, and a launch cannot check that
/// (the server may be defined only in the user's or the project's file, or nowhere), so the
/// launch fails closed rather than start a process that exits at once. Only a proven
/// `HardDeny(McpToolCall)` makes the compiler emit the key.
fn refuse_mcp_server_override(
    vendor: Vendor,
    target: ConfigTarget,
    key: &str,
) -> Result<(), CompileRefusal> {
    if key.starts_with("mcp_servers.") {
        return Err(CompileRefusal::NoPerSessionForm {
            vendor,
            target,
            reason: format!(
                "`-c {key}` aborts Codex at startup when the server is not defined in its \
                 configuration, which a launch cannot check; deny the server in the vendor's own \
                 configuration instead"
            ),
        });
    }
    Ok(())
}

/// The `-c` key a Codex `--remote` client may not set: the shared app-server owns it.
const CODEX_REMOTE_REFUSED_KEY: &str = "sandbox_workspace_write.writable_roots";

/// Refuses a `-c sandbox_workspace_write.writable_roots=…` override on a launch that is a
/// `codex --remote` client of a shared app-server ([`VendorFacts::remote_app_server`]). Codex
/// 0.172.0 exits at startup with "sandbox_workspace_write.writable_roots overrides are not
/// supported with --remote. Configure additional workspace roots on the server.", so the launch
/// fails closed here rather than start a process that exits at once (#697). The compiler emits
/// the key only for explicit roots (an external write allow); an empty list is left out.
fn refuse_remote_server_override(
    vendor: Vendor,
    target: ConfigTarget,
    key: &str,
    facts: &VendorFacts,
) -> Result<(), CompileRefusal> {
    if vendor == Vendor::Codex && facts.remote_app_server && key == CODEX_REMOTE_REFUSED_KEY {
        return Err(CompileRefusal::NoPerSessionForm {
            vendor,
            target,
            reason: format!(
                "this session is a `codex --remote` client of the shared app-server, and Codex \
                 refuses `-c {key}` there (\"writable_roots overrides are not supported with \
                 --remote. Configure additional workspace roots on the server.\"); add the \
                 directory to the app-server's own workspace roots, or drop the external write \
                 allow"
            ),
        });
    }
    Ok(())
}

/// The keys of the `-c key=value` overrides already in `args`.
fn codex_override_keys(args: &[String]) -> impl Iterator<Item = &str> {
    args.windows(2)
        .filter(|w| w[0] == "-c" || w[0] == "--config")
        .filter_map(|w| w[1].split_once('=').map(|(k, _)| k.trim()))
}

/// The `config.toml` file as `(dotted key, TOML value)` overrides, in key order.
fn codex_overrides(
    vendor: Vendor,
    file: &NativeFile,
) -> Result<Vec<(String, String)>, CompileRefusal> {
    let table: toml::Table = toml::from_str(&file.content).map_err(|e| {
        CompileRefusal::InternalInvariant(format!("the compiled Codex config is not TOML: {e}"))
    })?;
    let mut out = Vec::new();
    flatten(&table, &mut Vec::new(), &mut out).map_err(|reason| {
        CompileRefusal::NoPerSessionForm {
            vendor,
            target: file.target,
            reason,
        }
    })?;
    Ok(out)
}

fn flatten<'a>(
    table: &'a toml::Table,
    path: &mut Vec<&'a str>,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    for (key, value) in table {
        // Codex splits an override key on `.`, so each segment must be a plain bare key.
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "the key `{key}` cannot be one segment of a dotted `-c` key"
            ));
        }
        path.push(key);
        match value {
            toml::Value::Table(inner) => flatten(inner, path, out)?,
            leaf => out.push((path.join("."), toml_value(leaf)?)),
        }
        path.pop();
    }
    Ok(())
}

/// A leaf value in TOML spelling: a boolean, an integer, a basic string or an array of those.
fn toml_value(value: &toml::Value) -> Result<String, String> {
    Ok(match value {
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::String(s) => toml_string(s),
        toml::Value::Array(items) => {
            let items: Result<Vec<String>, String> = items
                .iter()
                .map(|item| match item {
                    toml::Value::Array(_) | toml::Value::Table(_) => {
                        Err("a nested array or table has no `-c` spelling here".to_owned())
                    }
                    item => toml_value(item),
                })
                .collect();
            format!("[{}]", items?.join(", "))
        }
        other => {
            return Err(format!(
                "a {} value has no `-c` spelling here",
                other.type_str()
            ));
        }
    })
}

/// A TOML basic string: `"` and `\` escaped, control characters as `\uXXXX`.
fn toml_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if c.is_control() => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod tests;
