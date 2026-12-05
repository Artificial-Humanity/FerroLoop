//! Tests of the launch compile: axes parity with `compile_posture`, the per-session forms of
//! native files, typed refusals and the `LaunchPermission` wire form.

use super::*;
use crate::permissions::{
    Capability, ChangeClass, ChangeField, CompileRefusal, CompiledPlan, ConfigTarget, Effect,
    NativeFile, NativeFormat, Pattern, PermissionPolicy, Posture, Preset, PresetPolicy, ProvenFact,
    SandboxChoice, Transport, UnenforcedDefaults, Vendor, VendorFacts, compile, compile_posture,
};
use serde_json::Value;

const POSTURES: [Posture; 5] = [
    Posture::Ask,
    Posture::AcceptEdits,
    Posture::Auto,
    Posture::Plan,
    Posture::Bypass,
];

/// The facts a launch and the vendor catalogs compile with: a PTY and nothing proven.
fn pty() -> VendorFacts {
    VendorFacts::new(Transport::Pty)
}

fn axes(posture: Posture, auto_approval: Option<AutoApproval>) -> LaunchPermission {
    LaunchPermission::Axes {
        posture,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval,
    }
}

fn count(args: &[String], flag: &str) -> usize {
    args.iter().filter(|a| *a == flag).count()
}

/// The value after the only `--settings` in `args`, parsed.
fn settings_arg(args: &[String]) -> Value {
    assert_eq!(count(args, "--settings"), 1, "{args:?}");
    let i = args.iter().position(|a| a == "--settings").unwrap();
    serde_json::from_str(&args[i + 1]).unwrap()
}

/// The `-c` overrides in `args`, as `key=value` strings.
fn overrides(args: &[String]) -> Vec<&str> {
    args.windows(2)
        .filter(|w| w[0] == "-c")
        .map(|w| w[1].as_str())
        .collect()
}

fn string_set(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

// ---------------------------------------------------------------- axes parity

/// An axes launch gives exactly what every launch compiles today: `compile_posture`, for every
/// vendor, posture and automatic-approval choice (explicit or the vendor default), refusals
/// included.
#[test]
fn axes_launch_equals_compile_posture() {
    let mut compiled = 0;
    for vendor in Vendor::ALL {
        let choices: Vec<Option<AutoApproval>> = std::iter::once(None)
            .chain(AutoApproval::ALL.into_iter().map(Some))
            .collect();
        for posture in POSTURES {
            for choice in &choices {
                let resolved = choice.unwrap_or_else(|| vendor.default_auto_approval());
                let today = compile_posture(vendor, &pty(), posture, resolved);
                let launch = compile_launch(vendor, &pty(), &axes(posture, *choice));
                match (today, launch) {
                    (Ok(today), Ok(launch)) => {
                        assert_eq!(launch.args(), today.launch_args.as_slice());
                        assert_eq!(launch.plan.receipts, today.receipts);
                        assert_eq!(launch.plan, today, "{vendor} {posture}");
                        compiled += 1;
                    }
                    (Err(today), Err(launch)) => assert_eq!(launch, today),
                    (today, launch) => {
                        panic!("{vendor} {posture} {choice:?}: {today:?} vs {launch:?}")
                    }
                }
            }
        }
    }
    // Every vendor launches at least `auto` with its default choice.
    assert!(compiled >= Vendor::ALL.len() * 2, "{compiled}");
}

// ---------------------------------------------------------------- catalog presets

/// The four catalog presets (`fl-vendor-adapters` `catalog_common::PRESETS`) as full policies:
/// (id, posture, sandbox, rule set).
const CATALOG: [(&str, Posture, SandboxChoice, Option<Preset>); 4] = [
    (
        "read-only",
        Posture::Plan,
        SandboxChoice::VendorDefault,
        Some(Preset::ReadOnly),
    ),
    ("ask", Posture::Ask, SandboxChoice::VendorDefault, None),
    (
        "workspace",
        Posture::Auto,
        SandboxChoice::VendorDefault,
        Some(Preset::WorkspaceWeb),
    ),
    ("full-access", Posture::Bypass, SandboxChoice::Off, None),
];

fn catalog_policy(
    posture: Posture,
    sandbox: SandboxChoice,
    rules: Option<Preset>,
    unenforced: UnenforcedDefaults,
) -> PermissionPolicy {
    let mut policy = match rules {
        Some(rules) => rules.policy(),
        None => PermissionPolicy::new(posture, sandbox),
    };
    policy.posture = posture;
    policy.sandbox = sandbox;
    policy.unenforced_defaults = unenforced;
    policy
}

/// A policy launch of a catalog preset, first refusing unenforced defaults and then, as the
/// catalog does, acknowledging them. Returns the policy that compiled (or the first refusal).
fn launch_preset(
    vendor: Vendor,
    posture: Posture,
    sandbox: SandboxChoice,
    rules: Option<Preset>,
) -> (PermissionPolicy, Result<LaunchCompile, CompileRefusal>) {
    let refuse = catalog_policy(posture, sandbox, rules, UnenforcedDefaults::Refuse);
    let first = compile_launch(vendor, &pty(), &LaunchPermission::Policy(refuse.clone()));
    let Err(refusal) = first else {
        return (refuse, first);
    };
    let ack = catalog_policy(posture, sandbox, rules, UnenforcedDefaults::Acknowledge);
    match compile_launch(vendor, &pty(), &LaunchPermission::Policy(ack.clone())) {
        Ok(launch) => (ack, Ok(launch)),
        Err(_) => (refuse, Err(refusal)),
    }
}

/// Every catalog preset launches as a policy or is refused with a typed refusal. A launch that
/// compiles carries no native file, and every file the full compiler emitted is in its argv:
/// Claude's settings as the one `--settings` argument, Codex's config keys as `-c` overrides.
/// Muse, Grok and Antigravity emit no native file for these presets.
#[test]
fn catalog_presets_launch_as_policies() {
    let mut summary = Vec::new();
    for vendor in Vendor::ALL {
        for (id, posture, sandbox, rules) in CATALOG {
            let (policy, launch) = launch_preset(vendor, posture, sandbox, rules);
            let launch = match launch {
                Ok(launch) => launch,
                Err(refusal) => {
                    summary.push(format!("{vendor} {id}: refused: {refusal}"));
                    continue;
                }
            };
            let plan = compile(vendor, &pty(), &policy).unwrap();
            assert!(launch.plan.config_files.is_empty(), "{vendor} {id}");
            let args = launch.args();
            match vendor {
                Vendor::Claude => {
                    assert!(count(args, "--settings") <= 1, "{args:?}");
                    for file in &plan.config_files {
                        assert_eq!(file.target, ConfigTarget::ClaudeSettings);
                        let content: Value = serde_json::from_str(&file.content).unwrap();
                        assert_eq!(settings_arg(args), content, "{vendor} {id}");
                    }
                }
                Vendor::Codex => {
                    let o = overrides(args);
                    for file in &plan.config_files {
                        assert_eq!(file.target, ConfigTarget::CodexConfig, "{vendor} {id}");
                        let table: toml::Table = toml::from_str(&file.content).unwrap();
                        for (section, value) in &table {
                            match value {
                                toml::Value::Table(t) => {
                                    for key in t.keys() {
                                        let k = format!("{section}.{key}=");
                                        assert!(o.iter().any(|x| x.starts_with(&k)), "{k} {o:?}");
                                    }
                                }
                                _ => {
                                    let k = format!("{section}=");
                                    assert!(o.iter().any(|x| x.starts_with(&k)), "{k} {o:?}");
                                }
                            }
                        }
                    }
                }
                Vendor::Muse | Vendor::Grok | Vendor::Antigravity => {
                    assert!(plan.config_files.is_empty(), "{vendor} {id}");
                    assert_eq!(launch.plan, plan, "{vendor} {id}: nothing to convert");
                }
            }
            summary.push(format!(
                "{vendor} {id} ({:?}): {}",
                policy.unenforced_defaults,
                args.join(" ")
            ));
        }
    }
    eprintln!("{}", summary.join("\n"));
}

/// Claude's catalog presets carry their rules in the one `--settings` argument: the read-only
/// preset's denies and the workspace preset's allows.
#[test]
fn claude_preset_rules_are_in_the_settings_argument() {
    let (_, read_only) = launch_preset(
        Vendor::Claude,
        Posture::Plan,
        SandboxChoice::VendorDefault,
        Some(Preset::ReadOnly),
    );
    let read_only = read_only.unwrap();
    let s = settings_arg(read_only.args());
    let deny = string_set(&s["permissions"]["deny"]);
    for entry in ["Edit(./**)", "WebFetch", "WebSearch", "Edit(.git/**)"] {
        assert!(deny.iter().any(|d| d == entry), "{entry} in {deny:?}");
    }
    assert!(string_set(&s["permissions"]["allow"]).contains(&"Read(./**)".to_owned()));
    assert!(
        read_only
            .args()
            .windows(2)
            .any(|w| w == ["--permission-mode", "plan"])
    );

    let (_, workspace) = launch_preset(
        Vendor::Claude,
        Posture::Auto,
        SandboxChoice::VendorDefault,
        Some(Preset::WorkspaceWeb),
    );
    let s = settings_arg(workspace.unwrap().args());
    let allow = string_set(&s["permissions"]["allow"]);
    for entry in ["Read(./**)", "Edit(./**)", "WebFetch", "WebSearch"] {
        assert!(allow.iter().any(|a| a == entry), "{entry} in {allow:?}");
    }
}

/// Codex's workspace preset carries its sandbox network keys as `-c` overrides, and the
/// read-only preset its web-search key.
#[test]
fn codex_preset_keys_are_config_overrides() {
    let (policy, workspace) = launch_preset(
        Vendor::Codex,
        Posture::Auto,
        SandboxChoice::VendorDefault,
        Some(Preset::WorkspaceWeb),
    );
    let workspace = workspace.unwrap();
    let o = overrides(workspace.args());
    assert!(
        o.contains(&"sandbox_workspace_write.network_access=true"),
        "{o:?}"
    );
    // No explicit root: a local launch still passes the empty list, which clears any root the
    // user's config file sets (an omitted key would keep them).
    assert!(
        o.contains(&"sandbox_workspace_write.writable_roots=[]"),
        "{o:?}"
    );
    assert!(workspace.args().contains(&"--search".to_owned()));
    // #697: the same launch as a `--remote` client of the shared app-server has no
    // `writable_roots` key at all (Codex refuses it there; the server sets the roots), and
    // otherwise the same arguments.
    let remote = compile_launch(
        Vendor::Codex,
        &pty().with_remote_app_server(true),
        &LaunchPermission::Policy(policy),
    )
    .unwrap();
    assert!(
        !remote.args().iter().any(|a| a.contains("writable_roots")),
        "{:?}",
        remote.args()
    );
    let strip = |args: &[String]| -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if args[i] == "-c"
                && args
                    .get(i + 1)
                    .is_some_and(|kv| kv.starts_with("sandbox_workspace_write.writable_roots="))
            {
                i += 2;
                continue;
            }
            out.push(args[i].clone());
            i += 1;
        }
        out
    };
    assert_eq!(remote.args(), strip(workspace.args()).as_slice());

    let (_, read_only) = launch_preset(
        Vendor::Codex,
        Posture::Plan,
        SandboxChoice::VendorDefault,
        Some(Preset::ReadOnly),
    );
    let read_only = read_only.unwrap();
    assert!(overrides(read_only.args()).contains(&"web_search=\"disabled\""));
    assert!(
        read_only
            .args()
            .windows(2)
            .any(|w| w == ["-s", "read-only"])
    );
}

// ---------------------------------------------------------------- Claude settings

/// A Claude launch with rules has exactly one `--settings`, even when one is already in the
/// arguments: the two are merged, and the merged argument takes the existing one's place.
#[test]
fn claude_settings_merge_into_one_argument() {
    let policy = Preset::Workspace.policy();
    let mut plan = compile(Vendor::Claude, &pty(), &policy).unwrap();
    assert_eq!(plan.config_files.len(), 1);
    plan.launch_args.splice(
        0..0,
        [
            "--settings".to_owned(),
            r#"{"env":{"A":"1"},"permissions":{"allow":["Bash(ls)"]}}"#.to_owned(),
        ],
    );
    let plan = per_session(plan, &pty()).unwrap();
    assert!(plan.config_files.is_empty());
    assert_eq!(plan.launch_args[0], "--settings");
    let s = settings_arg(&plan.launch_args);
    assert_eq!(s["env"]["A"], "1");
    let allow = string_set(&s["permissions"]["allow"]);
    assert_eq!(allow[0], "Bash(ls)");
    assert!(allow.contains(&"Edit(./**)".to_owned()), "{allow:?}");
    assert!(string_set(&s["permissions"]["deny"]).contains(&"WebFetch".to_owned()));
}

/// Two settings that disagree on one value are refused: neither may be dropped.
#[test]
fn claude_settings_conflict_is_refused() {
    let mut plan =
        compile_posture(Vendor::Claude, &pty(), Posture::Auto, AutoApproval::Native).unwrap();
    plan.launch_args
        .extend(["--settings=".to_owned() + r#"{"model":"a"}"#]);
    plan.config_files.push(NativeFile {
        target: ConfigTarget::ClaudeSettings,
        format: NativeFormat::Json,
        content: r#"{"model":"b"}"#.to_owned(),
    });
    assert!(matches!(
        per_session(plan, &pty()),
        Err(CompileRefusal::InternalInvariant(m)) if m.contains("`model`")
    ));
}

/// `merge_claude_settings` merges another settings document into a launch's one `--settings`
/// (or adds one when there is none), idempotently, and refuses a disagreeing value.
#[test]
fn merge_claude_settings_keeps_one_argument_and_refuses_a_conflict() {
    let hosted = r#"{"env":{"DISABLE_AUTOUPDATER":"1"}}"#;
    let mut args = compile_launch(
        Vendor::Claude,
        &pty(),
        &LaunchPermission::Policy(Preset::Workspace.policy()),
    )
    .unwrap()
    .args()
    .to_vec();
    let before = args.len();
    for _ in 0..2 {
        merge_claude_settings(&mut args, hosted).unwrap();
        assert_eq!(args.len(), before, "{args:?}");
    }
    assert_eq!(args.iter().filter(|a| *a == "--settings").count(), 1);
    let s = settings_arg(&args);
    assert_eq!(s["env"]["DISABLE_AUTOUPDATER"], "1");
    assert!(string_set(&s["permissions"]["allow"]).contains(&"Edit(./**)".to_owned()));

    let mut bare = vec!["--permission-mode".to_owned(), "auto".to_owned()];
    merge_claude_settings(&mut bare, hosted).unwrap();
    assert_eq!(bare, ["--permission-mode", "auto", "--settings", hosted]);

    let mut conflict = args.clone();
    let error =
        merge_claude_settings(&mut conflict, r#"{"env":{"DISABLE_AUTOUPDATER":"0"}}"#).unwrap_err();
    assert_eq!(
        error,
        CompileRefusal::InternalInvariant(
            "two settings disagree on `env.DISABLE_AUTOUPDATER`".into()
        )
    );
    let mut path = vec!["--settings".to_owned(), "/team/settings.json".to_owned()];
    assert!(merge_claude_settings(&mut path, hosted).is_err());
}

#[test]
fn merge_claude_settings_retains_progressive_argument_removal_on_refusal() {
    let mut args = [
        "--before",
        "--settings={}",
        "--middle",
        "--settings",
        "[]",
        "--after",
    ]
    .map(str::to_owned)
    .to_vec();
    let error = merge_claude_settings(&mut args, "{}").unwrap_err();
    assert_eq!(
        error,
        CompileRefusal::InternalInvariant(
            "an existing `--settings` argument is not inline JSON settings: not a JSON object"
                .into()
        )
    );
    assert_eq!(args, ["--before", "--middle", "--after"]);

    args.extend(["--settings={}".into(), "--settings".into()]);
    let error = merge_claude_settings(&mut args, "{}").unwrap_err();
    assert_eq!(
        error.to_string(),
        "internal safety audit failed: `--settings` without a value"
    );
    assert_eq!(args, ["--before", "--middle", "--after", "--settings"]);
}

/// A Claude policy launch carries its rules as a launch argument, so a rule edit needs a new
/// process: no field stays `pending_next_start`, and the plan needs a respawn.
#[test]
fn converted_rules_change_by_respawn() {
    let policy = Preset::Workspace.policy();
    let before = compile(Vendor::Claude, &pty(), &policy).unwrap();
    assert!(
        before
            .change_classes
            .iter()
            .any(|c| c.class == ChangeClass::PendingNextStart)
    );
    let launch = compile_launch(Vendor::Claude, &pty(), &LaunchPermission::Policy(policy)).unwrap();
    assert!(
        launch
            .plan
            .change_classes
            .iter()
            .all(|c| c.class != ChangeClass::PendingNextStart)
    );
    assert!(launch.plan.requires_respawn);
}

/// A Claude policy launch with no settings file (posture `bypass` with no rules emits none)
/// still carries any rule change by launch argument: its rule fields are `respawn`, not
/// `pending_next_start`.
#[test]
fn claude_policy_without_settings_changes_by_respawn() {
    let policy = PermissionPolicy::new(Posture::Bypass, SandboxChoice::VendorDefault);
    let before = compile(Vendor::Claude, &pty(), &policy).unwrap();
    assert!(before.config_files.is_empty(), "{:?}", before.config_files);
    assert!(
        before
            .change_classes
            .iter()
            .any(|c| c.class == ChangeClass::PendingNextStart)
    );
    let launch = compile_launch(Vendor::Claude, &pty(), &LaunchPermission::Policy(policy)).unwrap();
    for entry in &launch.plan.change_classes {
        assert_eq!(entry.class, ChangeClass::Respawn, "{:?}", entry.field);
    }
    assert_eq!(
        launch.plan.requires_respawn,
        requires_respawn(&launch.plan.change_classes, &launch.plan.receipts)
    );
}

/// With a hot posture channel proven, a Claude policy compile alone needs no respawn: the
/// posture is `session` and the rules are `pending_next_start`. The launch carries the rules as
/// an argument, so the same policy launched needs a respawn: `requires_respawn` is computed
/// again from the launch change classes.
#[test]
fn hot_posture_launch_needs_respawn_for_its_rules() {
    let facts = pty().with(ProvenFact::HotEdit(ChangeField::Posture));
    let policy = Preset::Workspace.policy();
    let posture_class = |plan: &CompiledPlan| {
        plan.change_classes
            .iter()
            .find(|e| e.field == ChangeField::Posture)
            .unwrap()
            .class
    };
    let before = compile(Vendor::Claude, &facts, &policy).unwrap();
    assert_eq!(posture_class(&before), ChangeClass::Session);
    assert!(!before.requires_respawn, "{:?}", before.change_classes);
    let launch = compile_launch(Vendor::Claude, &facts, &LaunchPermission::Policy(policy)).unwrap();
    assert_eq!(posture_class(&launch.plan), ChangeClass::Session);
    assert!(
        launch.plan.requires_respawn,
        "{:?}",
        launch.plan.change_classes
    );
}

// ---------------------------------------------------------------- Codex

/// A Codex shell rule compiles to an execpolicy rules file, which no launch argument carries:
/// the launch is refused, typed, although the full compile succeeds.
#[test]
fn codex_execpolicy_rules_refuse_the_launch() {
    let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
        Capability::ShellExec,
        Effect::Deny,
        Some(Pattern::ArgvPrefix {
            argv: vec!["git".into(), "push".into()],
        }),
    );
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let plan = compile(Vendor::Codex, &pty(), &policy).unwrap();
    assert!(
        plan.config_files
            .iter()
            .any(|f| f.target == ConfigTarget::CodexRules)
    );
    assert_eq!(
        compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)),
        Err(CompileRefusal::NoPerSessionForm {
            vendor: Vendor::Codex,
            target: ConfigTarget::CodexRules,
            reason: "execpolicy rules load only from a rules file under the vendor home; no launch argument carries them, and a launch writes no file".to_owned(),
        })
    );
}

/// A Codex shell `ask` with no prefix-rule form (no pattern, or a pure glob) tightens the
/// approval policy to `untrusted`, which the interactive CLI no longer accepts. The posture
/// gate does not see rules, and no rules file is emitted, so under `accept-edits` and `plan`
/// the launch is refused after the full compile, typed, naming the rule.
#[test]
fn codex_shell_ask_that_needs_untrusted_is_refused() {
    let patterns = [
        None,
        Some(Pattern::ShellGlob {
            glob: "* --force".into(),
        }),
    ];
    for posture in [Posture::AcceptEdits, Posture::Plan] {
        for pattern in &patterns {
            let policy = shell_ask(posture, None, pattern.clone());
            let plan = compile(Vendor::Codex, &pty(), &policy).unwrap();
            assert!(
                plan.launch_args
                    .windows(2)
                    .any(|w| w == ["-a", "untrusted"]),
                "{posture} {pattern:?}: {:?}",
                plan.launch_args
            );
            assert!(
                plan.config_files
                    .iter()
                    .all(|f| f.target != ConfigTarget::CodexRules),
                "{posture} {pattern:?}"
            );
            let rule = policy.rules[0].describe();
            match compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)) {
                Err(CompileRefusal::UnenforceableAsk {
                    vendor: Vendor::Codex,
                    rule: r,
                    reason,
                }) => {
                    assert_eq!(r, rule);
                    assert!(
                        reason.contains("no longer accepts approval untrusted"),
                        "{reason}"
                    );
                }
                other => panic!("{posture} {pattern:?}: {other:?}"),
            }
        }
    }
}

/// Under posture `auto` (default automatic approval or `vendor-reviewer`) and `bypass` a shell
/// `ask` is an invalid policy, so the launch never reaches `untrusted` (nor loses
/// `--approve-for-me`): it is refused, typed, before any compile.
#[test]
fn codex_shell_ask_under_auto_or_bypass_is_an_invalid_policy() {
    use crate::permissions::PolicyError;
    for (posture, auto_approval) in [
        (Posture::Auto, None),
        (Posture::Auto, Some(AutoApproval::VendorReviewer)),
        (Posture::Bypass, None),
    ] {
        let policy = shell_ask(posture, auto_approval, None);
        let launch = compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy));
        assert!(
            matches!(
                launch,
                Err(CompileRefusal::InvalidPolicy(
                    PolicyError::PostureDisablesChecks { .. }
                        | PolicyError::BypassWithRestrictions { .. }
                ))
            ),
            "{posture} {auto_approval:?}: {launch:?}"
        );
    }
}

/// A Codex shell `ask` with an argv prefix compiles to an execpolicy prompt rule, not to
/// `untrusted`, and is still refused for its rules file.
#[test]
fn codex_shell_ask_with_prefix_refuses_for_its_rules_file() {
    for posture in [Posture::AcceptEdits, Posture::Plan] {
        let policy = shell_ask(
            posture,
            None,
            Some(Pattern::ArgvPrefix {
                argv: vec!["git".into(), "push".into()],
            }),
        );
        let plan = compile(Vendor::Codex, &pty(), &policy).unwrap();
        assert!(
            !plan.launch_args.iter().any(|a| a == "untrusted"),
            "{posture}"
        );
        assert!(
            matches!(
                compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)),
                Err(CompileRefusal::NoPerSessionForm {
                    vendor: Vendor::Codex,
                    target: ConfigTarget::CodexRules,
                    ..
                })
            ),
            "{posture}"
        );
    }
}

fn shell_ask(
    posture: Posture,
    auto_approval: Option<AutoApproval>,
    pattern: Option<Pattern>,
) -> PermissionPolicy {
    let mut policy = PermissionPolicy::new(posture, SandboxChoice::VendorDefault).rule(
        Capability::ShellExec,
        Effect::Ask,
        pattern,
    );
    policy.auto_approval = auto_approval;
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    policy
}

/// A Codex policy launch with a `config.toml` keeps the shell rules `pending_next_start`: they
/// have no per-session form. Every other rule field changes by respawn.
#[test]
fn codex_shell_rules_keep_their_change_class() {
    let mut policy = Preset::WorkspaceWeb.policy();
    policy.posture = Posture::Auto;
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let plan = compile(Vendor::Codex, &pty(), &policy).unwrap();
    assert!(
        plan.config_files
            .iter()
            .any(|f| f.target == ConfigTarget::CodexConfig)
    );
    let launch = compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)).unwrap();
    for entry in &launch.plan.change_classes {
        let expected = if entry.field == ChangeField::Rules(Capability::ShellExec) {
            ChangeClass::PendingNextStart
        } else {
            ChangeClass::Respawn
        };
        assert_eq!(entry.class, expected, "{:?}", entry.field);
    }
    assert_eq!(
        launch.plan.requires_respawn,
        requires_respawn(&launch.plan.change_classes, &launch.plan.receipts)
    );
}

/// Nested tables flatten to dotted keys, and strings keep TOML quoting: a writable root with a
/// space.
#[test]
fn codex_config_flattens_to_dotted_overrides() {
    let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
        Capability::FsWriteExternal,
        Effect::Allow,
        Some(Pattern::AbsPathGlob {
            glob: "/opt/my dir/**".into(),
        }),
    );
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let launch = compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)).unwrap();
    let o = overrides(launch.args());
    assert!(
        o.contains(&r#"sandbox_workspace_write.writable_roots=["/opt/my dir"]"#),
        "{o:?}"
    );
    // Each override parses back as TOML.
    for kv in o {
        let (_, value) = kv.split_once('=').unwrap();
        toml::from_str::<toml::Table>(&format!("v = {value}")).unwrap();
    }
}

/// #697: a hosted Codex launch is a `codex --remote` client of the shared app-server, and Codex
/// refuses a `writable_roots` override there. A policy that needs explicit roots is refused with
/// a typed refusal that names the server-side setting; a local launch keeps the override. The
/// `network_access` and `/tmp` keys are not refused under `--remote`.
#[test]
fn codex_remote_launch_refuses_explicit_writable_roots() {
    let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
        Capability::FsWriteExternal,
        Effect::Allow,
        Some(Pattern::AbsPathGlob {
            glob: "/data/out/**".into(),
        }),
    );
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let permission = LaunchPermission::Policy(policy);
    let remote = pty().with_remote_app_server(true);
    match compile_launch(Vendor::Codex, &remote, &permission) {
        Err(CompileRefusal::NoPerSessionForm {
            vendor: Vendor::Codex,
            target: ConfigTarget::CodexConfig,
            reason,
        }) => {
            assert!(reason.contains("--remote"), "{reason}");
            assert!(
                reason.contains("Configure additional workspace roots on the server"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
    let local = compile_launch(Vendor::Codex, &pty(), &permission).unwrap();
    assert!(
        overrides(local.args())
            .contains(&r#"sandbox_workspace_write.writable_roots=["/data/out"]"#),
        "{:?}",
        local.args()
    );

    // The other `[sandbox_workspace_write]` keys pass under `--remote`.
    let plan = per_session(
        codex_plan_with_config(
            "[sandbox_workspace_write]\nnetwork_access = true\nexclude_slash_tmp = true\nexclude_tmpdir_env_var = true\n",
        ),
        &remote,
    )
    .unwrap();
    let o = overrides(&plan.launch_args);
    for key in [
        "sandbox_workspace_write.network_access=true",
        "sandbox_workspace_write.exclude_slash_tmp=true",
        "sandbox_workspace_write.exclude_tmpdir_env_var=true",
    ] {
        assert!(o.contains(&key), "{o:?}");
    }

    // The fact is Codex's: it changes no other vendor's launch, posture-only or with rules (the
    // "Work in the project" rule set, and an external write allow like the one refused above).
    let mut workspace_web = Preset::WorkspaceWeb.policy();
    workspace_web.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let mut permissions = vec![LaunchPermission::Policy(workspace_web), permission.clone()];
    for posture in [Posture::Auto, Posture::Plan] {
        permissions.push(LaunchPermission::axes(posture));
    }
    for vendor in Vendor::ALL.into_iter().filter(|v| *v != Vendor::Codex) {
        for permission in &permissions {
            assert_eq!(
                compile_launch(vendor, &remote, permission),
                compile_launch(vendor, &pty(), permission),
                "{vendor} {permission:?}"
            );
        }
    }
}

/// #697: on a hosted Codex launch the `network_access=true` line stays Exact, so the open
/// network is still disclosed, but its note says the key only reaches the shared app-server and
/// is not runtime-proven to apply there. A local launch keeps the plain note.
#[test]
fn codex_remote_network_receipt_does_not_claim_the_server_applies_it() {
    let mut policy = Preset::WorkspaceWeb.policy();
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let network_line = |facts: &VendorFacts| {
        let plan = compile(Vendor::Codex, facts, &policy).unwrap();
        plan.receipts
            .into_iter()
            .find(|l| l.native == ["network_access=true"])
            .expect("a network_access=true line")
    };
    let remote = network_line(&pty().with_remote_app_server(true));
    assert_eq!(remote.class, crate::permissions::ReceiptClass::Exact);
    assert_eq!(
        remote.note,
        "sandbox network on: passed to the shared app-server with --remote; not runtime-proven \
         that the server applies it"
    );
    let local = network_line(&pty());
    assert_eq!(local.class, crate::permissions::ReceiptClass::Exact);
    assert_eq!(local.note, "sandbox network on");
}

#[test]
fn codex_scoped_allow_keeps_the_broad_network_grant() {
    let mut policy = PermissionPolicy::new(Posture::AcceptEdits, SandboxChoice::VendorDefault)
        .rule(Capability::NetworkWeb, Effect::Allow, None)
        .rule(
            Capability::NetworkWeb,
            Effect::Allow,
            Some(Pattern::Domain {
                domain: "example.com".into(),
            }),
        );
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let permission = LaunchPermission::Policy(policy);
    for facts in [pty(), pty().with_remote_app_server(true)] {
        let launch = compile_launch(Vendor::Codex, &facts, &permission).unwrap();
        assert_eq!(count(launch.args(), "--search"), 1);
        let config = overrides(launch.args());
        assert!(config.contains(&"sandbox_workspace_write.network_access=true"));
        assert!(config.iter().all(|arg| !arg.starts_with("web_search=")));
    }
}

/// #697: on a hosted Codex launch in the workspace-write sandbox the shared app-server sets the
/// extra writable roots, which FerroLoop does not know. The canonical external-write default is
/// then not enforced: its receipt line is `Unsupported` with the hosted note, and the plan lists
/// it as an ungated ask (disclosed, never refused). A local launch keeps the exact line.
#[test]
fn codex_hosted_external_write_default_is_disclosed_not_enforced() {
    use crate::permissions::{ReceiptClass, ReceiptSubject, UnenforcedItem};
    let mut policy = Preset::WorkspaceWeb.policy();
    policy.posture = Posture::Auto;
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let permission = LaunchPermission::Policy(policy);
    let external_write = |facts: &VendorFacts| {
        let launch = compile_launch(Vendor::Codex, facts, &permission).unwrap();
        let line = launch
            .plan
            .receipts
            .iter()
            .find(|l| l.subject == ReceiptSubject::Capability(Capability::FsWriteExternal))
            .cloned()
            .expect("an external-write line");
        (line, launch.plan.unenforced)
    };
    let ungated = UnenforcedItem {
        capability: Capability::FsWriteExternal,
        vendor: Vendor::Codex,
        kind: Effect::Ask,
    };
    let (hosted, unenforced) = external_write(&pty().with_remote_app_server(true));
    assert_eq!(hosted.origin, crate::permissions::Origin::Default);
    assert_eq!(hosted.class, ReceiptClass::Unsupported);
    assert_eq!(
        hosted.note,
        crate::permissions::CODEX_HOSTED_WRITABLE_ROOTS_NOTE
    );
    assert!(unenforced.contains(&ungated), "{unenforced:?}");
    let (local, unenforced) = external_write(&pty());
    assert_eq!(local.class, ReceiptClass::Exact);
    assert!(!unenforced.contains(&ungated), "{unenforced:?}");

    // A policy that names only an external-write allow (here one with no writable-root form,
    // so it is not granted) leaves the rest to the canonical ask: disclosed the same way.
    let mut allow_only = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
        Capability::FsWriteExternal,
        Effect::Allow,
        Some(Pattern::AbsPathGlob {
            glob: "/data/*.log".into(),
        }),
    );
    allow_only.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let allow_only = LaunchPermission::Policy(allow_only);
    let hosted = compile_launch(
        Vendor::Codex,
        &pty().with_remote_app_server(true),
        &allow_only,
    )
    .unwrap();
    assert!(
        hosted
            .plan
            .receipts
            .iter()
            .any(|l| l.origin == crate::permissions::Origin::Default
                && l.subject == ReceiptSubject::Capability(Capability::FsWriteExternal)
                && l.class == ReceiptClass::Unsupported
                && l.note == crate::permissions::CODEX_HOSTED_WRITABLE_ROOTS_NOTE),
        "{:?}",
        hosted.plan.receipts
    );
    assert!(hosted.plan.unenforced.contains(&ungated));
    let local = compile_launch(Vendor::Codex, &pty(), &allow_only).unwrap();
    assert!(!local.plan.unenforced.contains(&ungated));
    assert!(
        !local
            .plan
            .receipts
            .iter()
            .any(|l| l.origin == crate::permissions::Origin::Default
                && l.subject == ReceiptSubject::Capability(Capability::FsWriteExternal))
    );
}

/// #697: an explicit external-write deny or ask has no enforcement on a hosted Codex launch in
/// the workspace-write sandbox (the server's extra writable roots are unknown), so the compile
/// refuses it before spawn with a typed refusal that names the server-set roots. A local launch
/// compiles it, and so does a hosted launch in the read-only sandbox, which writes nowhere. A
/// deny is checked at `accept-edits`; an ask needs the `ask` posture (no other workspace-write
/// posture takes a write ask), with a workspace write allow so the sandbox stays
/// workspace-write. Codex launches no `ask` posture, so the ask case is the compile itself.
#[test]
fn codex_hosted_external_write_deny_or_ask_is_refused() {
    let hosted = pty().with_remote_app_server(true);
    let with_rule = |posture, effect, pattern: Option<Pattern>| {
        let mut p = PermissionPolicy::new(posture, SandboxChoice::VendorDefault)
            .rule(Capability::FsWriteWorkspace, Effect::Allow, None)
            .rule(Capability::FsWriteExternal, effect, pattern);
        p.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        p
    };
    let etc = || {
        Some(Pattern::AbsPathGlob {
            glob: "/etc/**".into(),
        })
    };
    for pattern in [None, etc()] {
        let deny = LaunchPermission::Policy(with_rule(
            Posture::AcceptEdits,
            Effect::Deny,
            pattern.clone(),
        ));
        match compile_launch(Vendor::Codex, &hosted, &deny) {
            Err(CompileRefusal::UnenforceableDeny {
                vendor: Vendor::Codex,
                reason,
                ..
            }) => assert!(reason.contains("sets the extra writable roots"), "{reason}"),
            other => panic!("deny {pattern:?}: {other:?}"),
        }
        let local = compile_launch(Vendor::Codex, &pty(), &deny)
            .unwrap_or_else(|e| panic!("deny {pattern:?} local: {e}"));
        assert!(
            local
                .args()
                .windows(2)
                .any(|w| w == ["-s", "workspace-write"]),
            "{:?}",
            local.args()
        );
    }
    for pattern in [None, etc()] {
        let ask = with_rule(Posture::Ask, Effect::Ask, pattern.clone());
        match compile(Vendor::Codex, &hosted, &ask) {
            Err(CompileRefusal::UnenforceableAsk {
                vendor: Vendor::Codex,
                reason,
                ..
            }) => assert!(reason.contains("sets the extra writable roots"), "{reason}"),
            other => panic!("ask {pattern:?}: {other:?}"),
        }
        let local = compile(Vendor::Codex, &pty(), &ask)
            .unwrap_or_else(|e| panic!("ask {pattern:?} local: {e}"));
        assert!(
            local
                .launch_args
                .windows(2)
                .any(|w| w == ["-s", "workspace-write"]),
            "{:?}",
            local.launch_args
        );
    }
    // The read-only sandbox (`plan`) writes nowhere: the server's roots do not apply.
    for effect in [Effect::Deny, Effect::Ask] {
        let mut p = PermissionPolicy::new(Posture::Plan, SandboxChoice::VendorDefault).rule(
            Capability::FsWriteExternal,
            effect,
            None,
        );
        p.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        let read_only = compile_launch(Vendor::Codex, &hosted, &LaunchPermission::Policy(p))
            .unwrap_or_else(|e| panic!("{effect:?} hosted read-only: {e}"));
        assert!(
            read_only
                .args()
                .windows(2)
                .any(|w| w == ["-s", "read-only"]),
            "{:?}",
            read_only.args()
        );
    }
}

/// A disabled MCP server compiles to `[mcp_servers.<s>] enabled = false` (only with
/// `HardDeny(McpToolCall)` proven). As `-c mcp_servers.<s>.enabled=false` it aborts Codex at
/// startup when the server is not defined, which a launch cannot check: the launch is refused,
/// typed, although the full compile succeeds.
#[test]
fn codex_mcp_server_override_refuses_the_launch() {
    let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
        Capability::McpToolCall,
        Effect::Deny,
        Some(Pattern::Mcp {
            server: "files".into(),
            tool: None,
        }),
    );
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let facts = pty().with(ProvenFact::HardDeny(Capability::McpToolCall));
    let plan = compile(Vendor::Codex, &facts, &policy).unwrap();
    assert!(
        plan.config_files
            .iter()
            .any(|f| f.content.contains("[mcp_servers.files]")),
        "{:?}",
        plan.config_files
    );
    let refusal =
        compile_launch(Vendor::Codex, &facts, &LaunchPermission::Policy(policy)).unwrap_err();
    assert!(
        matches!(
            &refusal,
            CompileRefusal::NoPerSessionForm {
                vendor: Vendor::Codex,
                target: ConfigTarget::CodexConfig,
                reason,
            } if reason.contains("mcp_servers.files.enabled")
        ),
        "{refusal:?}"
    );
    // The same key added by hand to an axes plan is refused the same way.
    assert!(matches!(
        per_session(
            codex_plan_with_config("[mcp_servers.x]\nenabled = false\n"),
            &pty()
        ),
        Err(CompileRefusal::NoPerSessionForm { .. })
    ));
}

/// With a hot edit of every rule field proven, a policy launch still changes each
/// argument-delivered rule field by respawn: no channel edits a running process's arguments.
/// Codex shell rules have no per-session form and keep their class. Posture keeps its class.
#[test]
fn hot_rule_fields_change_by_respawn_in_a_policy_launch() {
    let mut facts = pty().with(ProvenFact::HotEdit(ChangeField::Posture));
    for cap in Capability::ALL {
        facts = facts.with(ProvenFact::HotEdit(ChangeField::Rules(cap)));
    }
    let mut checked = Vec::new();
    for vendor in Vendor::ALL {
        let mut policy = Preset::WorkspaceWeb.policy();
        policy.posture = Posture::Auto;
        policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        let Ok(before) = compile(vendor, &facts, &policy) else {
            continue;
        };
        assert!(
            before
                .change_classes
                .iter()
                .any(|c| c.class == ChangeClass::Hot),
            "{vendor:?}"
        );
        let Ok(launch) = compile_launch(vendor, &facts, &LaunchPermission::Policy(policy)) else {
            continue;
        };
        checked.push(vendor);
        for entry in &launch.plan.change_classes {
            match entry.field {
                ChangeField::Rules(Capability::ShellExec) if vendor == Vendor::Codex => {
                    let original = before
                        .change_classes
                        .iter()
                        .find(|c| c.field == entry.field)
                        .unwrap();
                    assert_eq!(entry.class, original.class, "{vendor:?}");
                }
                ChangeField::Rules(_) => {
                    assert_eq!(entry.class, ChangeClass::Respawn, "{vendor:?} {entry:?}")
                }
                ChangeField::Posture => {
                    assert_eq!(entry.class, ChangeClass::Session, "{vendor:?}")
                }
                ChangeField::Sandbox => {
                    assert_eq!(entry.class, ChangeClass::Respawn, "{vendor:?}")
                }
            }
        }
    }
    assert!(checked.contains(&Vendor::Claude), "{checked:?}");
    assert!(checked.contains(&Vendor::Codex), "{checked:?}");
}

/// The helpers a launcher uses on a stored permission.
#[test]
fn launch_permission_helpers() {
    let legacy = LaunchPermission::axes(Posture::Plan);
    assert!(legacy.is_posture_only());
    assert_eq!(legacy.posture(), Posture::Plan);
    assert_eq!(legacy.auto_approval(), None);
    let filled = legacy.clone().or_auto_approval(Some(AutoApproval::Native));
    assert_eq!(filled.auto_approval(), Some(AutoApproval::Native));
    assert!(!filled.is_posture_only());
    // An explicit choice stays.
    assert_eq!(
        filled
            .or_auto_approval(Some(AutoApproval::AskHuman))
            .auto_approval(),
        Some(AutoApproval::Native)
    );
    let sandboxed = LaunchPermission::Axes {
        posture: Posture::Auto,
        sandbox: SandboxChoice::Off,
        auto_approval: None,
    };
    assert!(!sandboxed.is_posture_only());
    let policy = LaunchPermission::Policy(Preset::Workspace.policy());
    assert!(!policy.is_posture_only());
    let moved = policy.clone().with_posture(Posture::AcceptEdits);
    assert_eq!(moved.posture(), Posture::AcceptEdits);
    let LaunchPermission::Policy(moved) = moved else {
        panic!()
    };
    let LaunchPermission::Policy(original) = policy else {
        panic!()
    };
    assert_eq!(moved.rules, original.rules);
    assert_eq!(moved.sandbox, original.sandbox);
}

/// A key segment Codex would split, or a value with no `-c` spelling, is refused, typed.
#[test]
fn codex_config_without_override_form_is_refused() {
    let plan = |content: &str| {
        let mut plan =
            compile_posture(Vendor::Codex, &pty(), Posture::Auto, AutoApproval::AskHuman).unwrap();
        plan.config_files.push(NativeFile {
            target: ConfigTarget::CodexConfig,
            format: NativeFormat::Toml,
            content: content.to_owned(),
        });
        plan
    };
    for content in [
        "[mcp_servers.\"a.b\"]\nenabled = false\n",
        "x = 1.5\n",
        "x = [[1]]\n",
    ] {
        assert!(
            matches!(
                per_session(plan(content), &pty()),
                Err(CompileRefusal::NoPerSessionForm {
                    target: ConfigTarget::CodexConfig,
                    ..
                })
            ),
            "{content}"
        );
    }
}

/// A Codex plan under posture `auto` with `config.toml` content added as a native file.
fn codex_plan_with_config(content: &str) -> CompiledPlan {
    let mut plan =
        compile_posture(Vendor::Codex, &pty(), Posture::Auto, AutoApproval::AskHuman).unwrap();
    plan.config_files.push(NativeFile {
        target: ConfigTarget::CodexConfig,
        format: NativeFormat::Toml,
        content: content.to_owned(),
    });
    plan
}

/// The `writable_roots` override in `args`, parsed back with the TOML crate.
fn writable_roots(args: &[String]) -> Vec<String> {
    let o: Vec<&str> = overrides(args)
        .into_iter()
        .filter(|kv| kv.starts_with("sandbox_workspace_write.writable_roots="))
        .collect();
    assert_eq!(o.len(), 1, "{args:?}");
    let (_, value) = o[0].split_once('=').unwrap();
    let back: toml::Table = toml::from_str(&format!("v = {value}")).unwrap();
    back["v"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

/// External write roots with hostile characters reach Codex `writable_roots` as one `-c`
/// value that the TOML crate parses back to exactly the roots. A quote, `=`, `#` and U+2028
/// go through the full launch compile. The policy refuses `\` and control characters, so those
/// reach the conversion only in a native file.
#[test]
fn codex_writable_roots_with_hostile_characters_parse_back() {
    let roots = [
        "/opt/a\"b",
        "/opt/c=d",
        "/opt/e#f",
        "/opt/g\u{2028}h",
        "/opt/i\" = \"j # k",
    ];
    let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault);
    for root in roots {
        policy = policy.rule(
            Capability::FsWriteExternal,
            Effect::Allow,
            Some(Pattern::AbsPathGlob {
                glob: format!("{root}/**"),
            }),
        );
    }
    policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    let launch = compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)).unwrap();
    let mut expected: Vec<String> = roots.iter().map(|r| (*r).to_owned()).collect();
    expected.sort();
    assert_eq!(writable_roots(launch.args()), expected);

    // The policy refuses a root with `\` or a control character.
    for root in ["/opt/a\\b", "/opt/c\nd", "/opt/e\u{7f}f"] {
        let mut policy = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
            Capability::FsWriteExternal,
            Effect::Allow,
            Some(Pattern::AbsPathGlob {
                glob: format!("{root}/**"),
            }),
        );
        policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        assert!(
            matches!(
                compile_launch(Vendor::Codex, &pty(), &LaunchPermission::Policy(policy)),
                Err(CompileRefusal::InvalidPolicy(_))
            ),
            "{root:?}"
        );
    }

    // In a native file they are converted and parse back.
    let roots = [
        "/opt/a\"b",
        "/opt/a\\b",
        "/opt/c\nd",
        "/opt/e\u{7f}f",
        "/opt/g\u{2028}h",
        "/opt/i=j#k",
    ];
    let mut section = toml::Table::new();
    section.insert(
        "writable_roots".into(),
        toml::Value::Array(roots.iter().map(|r| toml::Value::from(*r)).collect()),
    );
    let mut config = toml::Table::new();
    config.insert(
        "sandbox_workspace_write".into(),
        toml::Value::Table(section),
    );
    let plan = per_session(
        codex_plan_with_config(&toml::to_string(&config).unwrap()),
        &pty(),
    )
    .unwrap();
    assert_eq!(writable_roots(&plan.launch_args), roots);
}

/// The conversion refuses a `config.toml` key that the launch arguments already set: Codex
/// lets a later duplicate key win silently. The same config converts without the clash.
fn assert_override_clash_refused(existing: [&str; 2]) {
    let content = "web_search = \"disabled\"\n";
    per_session(codex_plan_with_config(content), &pty()).unwrap();
    let mut plan = codex_plan_with_config(content);
    plan.launch_args.extend(existing.map(str::to_owned));
    assert!(
        matches!(
            per_session(plan, &pty()),
            Err(CompileRefusal::InternalInvariant(m)) if m == "`-c web_search` is set twice"
        ),
        "{existing:?}"
    );
}

#[test]
fn codex_override_clash_with_short_form_is_refused() {
    assert_override_clash_refused(["-c", "web_search=\"live\""]);
}

#[test]
fn codex_override_clash_with_long_form_is_refused() {
    assert_override_clash_refused(["--config", "web_search=\"live\""]);
}

#[test]
fn codex_override_clash_with_spaced_key_is_refused() {
    assert_override_clash_refused(["-c", " web_search = \"live\""]);
}

#[test]
fn codex_checks_all_override_syntax_before_admitting_any_key() {
    let malformed = codex_plan_with_config("[mcp_servers.files]\nenabled = false\nz = [\n");
    assert!(matches!(
        per_session(malformed, &pty()),
        Err(CompileRefusal::InternalInvariant(message))
            if message.starts_with("the compiled Codex config is not TOML: ")
    ));

    let unrepresentable = codex_plan_with_config("[mcp_servers.files]\nenabled = false\nz = 1.5\n");
    assert!(matches!(
        per_session(unrepresentable, &pty()),
        Err(CompileRefusal::NoPerSessionForm {
            vendor: Vendor::Codex,
            target: ConfigTarget::CodexConfig,
            reason,
        }) if reason == "a float value has no `-c` spelling here"
    ));
}

/// A datetime value has no `-c` spelling: the conversion refuses it, typed, also in an array.
#[test]
fn codex_config_datetime_is_refused() {
    for content in [
        "x = 1979-05-27T07:32:00Z\n",
        "x = 1979-05-27\n",
        "x = 07:32:00\n",
        "x = [1979-05-27T07:32:00Z]\n",
    ] {
        assert!(
            matches!(
                per_session(codex_plan_with_config(content), &pty()),
                Err(CompileRefusal::NoPerSessionForm {
                    vendor: Vendor::Codex,
                    target: ConfigTarget::CodexConfig,
                    ..
                })
            ),
            "{content}"
        );
    }
}

/// Integers and booleans are written bare, never as strings, also in arrays.
#[test]
fn codex_config_integers_and_booleans_are_bare() {
    let plan = per_session(
        codex_plan_with_config(
            "n = 5\nneg = -3\nyes = true\nno = false\nlist = [1, 2]\nflags = [true, false]\n",
        ),
        &pty(),
    )
    .unwrap();
    let o = overrides(&plan.launch_args);
    for kv in [
        "n=5",
        "neg=-3",
        "yes=true",
        "no=false",
        "list=[1, 2]",
        "flags=[true, false]",
    ] {
        assert!(o.contains(&kv), "{kv} in {o:?}");
    }
}

// ---------------------------------------------------------------- gate and other vendors

/// A policy launch is refused for a posture a launch cannot start, as an axes launch is, even
/// though the full compiler accepts it (Codex and Antigravity `ask`).
#[test]
fn policy_launch_keeps_the_launch_posture_gate() {
    for vendor in [Vendor::Codex, Vendor::Antigravity] {
        let mut ack = PermissionPolicy::new(Posture::Ask, SandboxChoice::VendorDefault);
        ack.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        assert!(compile(vendor, &pty(), &ack).is_ok(), "{vendor}");
        assert!(
            matches!(
                compile_launch(vendor, &pty(), &LaunchPermission::Policy(ack)),
                Err(CompileRefusal::PostureNotEnforceable {
                    posture: Posture::Ask,
                    ..
                })
            ),
            "{vendor}"
        );
    }
}

/// A native file a vendor has no per-session form for is refused, never dropped.
#[test]
fn foreign_native_file_is_refused() {
    for vendor in [
        Vendor::Muse,
        Vendor::Grok,
        Vendor::Antigravity,
        Vendor::Codex,
    ] {
        let mut plan: CompiledPlan = compile_posture(
            vendor,
            &pty(),
            Posture::Auto,
            vendor.default_auto_approval(),
        )
        .unwrap();
        plan.config_files.push(NativeFile {
            target: ConfigTarget::ClaudeSettings,
            format: NativeFormat::Json,
            content: "{}".to_owned(),
        });
        assert!(
            matches!(
                per_session(plan, &pty()),
                Err(CompileRefusal::NoPerSessionForm {
                    target: ConfigTarget::ClaudeSettings,
                    ..
                })
            ),
            "{vendor}"
        );
    }
}

/// Muse, Grok and Antigravity compile their rules into launch arguments only, for every rule
/// preset: there is nothing to convert.
#[test]
fn other_vendors_emit_no_native_file() {
    for vendor in [Vendor::Muse, Vendor::Grok, Vendor::Antigravity] {
        for preset in Preset::ALL {
            for unenforced in [UnenforcedDefaults::Refuse, UnenforcedDefaults::Acknowledge] {
                let mut policy = preset.policy();
                policy.unenforced_defaults = unenforced;
                if let Ok(plan) = compile(vendor, &pty(), &policy) {
                    assert!(plan.config_files.is_empty(), "{vendor} {preset:?}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------- wire form

fn golden(value: &LaunchPermission, json: &str) {
    assert_eq!(serde_json::to_string(value).unwrap(), json);
    assert_eq!(
        &serde_json::from_str::<LaunchPermission>(json).unwrap(),
        value
    );
}

#[test]
fn launch_permission_wire_form_is_stable() {
    golden(
        &axes(Posture::Auto, None),
        r#"{"kind":"axes","posture":"auto"}"#,
    );
    golden(
        &LaunchPermission::Axes {
            posture: Posture::Bypass,
            sandbox: SandboxChoice::Off,
            auto_approval: Some(AutoApproval::AskHuman),
        },
        r#"{"kind":"axes","posture":"bypass","sandbox":"off","auto_approval":"ask-human"}"#,
    );
    golden(
        &LaunchPermission::Policy(Preset::Workspace.policy()),
        r#"{"kind":"policy","schema_version":1,"posture":"ask","sandbox":"vendor-default","require_fs_enforcement":false,"unenforced_defaults":"refuse","rules":[{"capability":"fs_read_workspace","effect":"allow"},{"capability":"fs_write_workspace","effect":"allow"},{"capability":"network_web","effect":"deny"}]}"#,
    );
    // Unknown fields are refused in both forms; the tag is required.
    for bad in [
        r#"{"kind":"axes","posture":"auto","rules":[]}"#,
        r#"{"kind":"policy","schema_version":1,"posture":"ask","sandbox":"vendor-default","extra":1}"#,
        r#"{"posture":"auto"}"#,
        r#"{"kind":"preset","posture":"auto"}"#,
    ] {
        assert!(
            serde_json::from_str::<LaunchPermission>(bad).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn from_preset_matches_the_catalog_compile() {
    use ferrohost_contracts::{PermissionPreset, RulePreset};
    let preset = |rules, posture, sandbox, unenforced_defaults| PermissionPreset {
        id: "x".into(),
        label: "X".into(),
        description: None,
        posture,
        sandbox,
        auto_approval: None,
        rules,
        unenforced_defaults,
        requires_confirmation: false,
        is_default: false,
    };
    assert_eq!(
        LaunchPermission::from_preset(
            &preset(
                None,
                Posture::Bypass,
                SandboxChoice::Off,
                UnenforcedDefaults::Refuse
            ),
            None
        ),
        LaunchPermission::Axes {
            posture: Posture::Bypass,
            sandbox: SandboxChoice::Off,
            auto_approval: None
        }
    );
    let LaunchPermission::Policy(policy) = LaunchPermission::from_preset(
        &preset(
            Some(RulePreset::WorkspaceWeb),
            Posture::Auto,
            SandboxChoice::VendorDefault,
            UnenforcedDefaults::Acknowledge,
        ),
        Some(AutoApproval::AskHuman),
    ) else {
        panic!("a rule set is a policy");
    };
    assert_eq!(policy.posture, Posture::Auto);
    assert_eq!(policy.auto_approval, Some(AutoApproval::AskHuman));
    assert_eq!(policy.unenforced_defaults, UnenforcedDefaults::Acknowledge);
    assert_eq!(policy.rules, Preset::WorkspaceWeb.policy().rules);
}
