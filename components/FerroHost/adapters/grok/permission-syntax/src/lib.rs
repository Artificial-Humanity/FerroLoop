//! Read native Grok Build permission settings and render caller-selected permissions.

use ferrohost_contracts::{AutoApproval, NativePermissionSupport, Transport};
use ferrohost_tool_permission_syntax::{Dialect, Effect, Rule, Translation, file_tool_rule};

/// Native transports and automatic reviewer choices supported by the permission compiler.
pub const PERMISSION_SUPPORT: NativePermissionSupport =
    NativePermissionSupport::new(&[Transport::Pty], &[AutoApproval::Native]);

/// Workspace globs for Grok's settings files.
pub const PROTECTED_SETTINGS_GLOBS: &[&str] = &[".grok/config.toml"];

/// Workspace globs for Grok's tool configuration.
pub const PROTECTED_TOOL_CONFIG_GLOBS: &[&str] = &[".grok/**", ".mcp.json"];

const WRITE_TOOLS: [&str; 2] = ["Edit", "Write"];
const RULE_DIALECT: Dialect = Dialect::new(
    &WRITE_TOOLS,
    PROTECTED_SETTINGS_GLOBS,
    PROTECTED_TOOL_CONFIG_GLOBS,
    "emulation: the vendor has no protected-path rule; Edit/Write rules bind those tools only",
);

/// Render a native tool rule using Grok's file tools and protected paths.
pub fn render_rule(rule: Rule<'_>, effect: Effect) -> Translation {
    RULE_DIALECT.render(rule, effect)
}

/// A literal `[ui] yolo = true` takes precedence over the configured permission mode.
pub fn configured_permission_mode(config: &toml::Table) -> Option<&str> {
    let ui = config.get("ui")?.as_table()?;
    if ui.get("yolo").and_then(toml::Value::as_bool) == Some(true) {
        return Some("yolo");
    }
    let mode = ui.get("permission_mode")?.as_str()?.trim();
    (!mode.is_empty()).then_some(mode)
}

/// Render both file-write forms. Grok has no verified folding of `Write` into `Edit`.
pub fn write_rules(path: &str) -> [String; 2] {
    WRITE_TOOLS.map(|tool| file_tool_rule(tool, path))
}

/// The native switch for disabling web search.
pub const DISABLE_WEB_SEARCH: &str = "--disable-web-search";

/// A native permission mode selected by the caller.
#[derive(Clone, Copy)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    Auto,
    Plan,
    BypassPermissions,
}

impl PermissionMode {
    /// Render the selected mode as two launch arguments.
    pub fn args(self) -> [String; 2] {
        let value = match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        };
        ["--permission-mode", value].map(str::to_owned)
    }
}

/// Render a profile the caller selected and validated.
pub fn sandbox_args(profile: String) -> [String; 2] {
    ["--sandbox".to_owned(), profile]
}

/// Render the caller's compiled rules, placing every deny before any allow.
pub fn rule_args(deny: Vec<String>, allow: Vec<String>) -> impl Iterator<Item = String> {
    deny.into_iter()
        .flat_map(|rule| ["--deny".to_owned(), rule])
        .chain(
            allow
                .into_iter()
                .flat_map(|rule| ["--allow".to_owned(), rule]),
        )
}

/// Render an external root the caller already approved. The root is one argument.
pub fn add_dir_args(root: String) -> [String; 2] {
    ["--add-dir".to_owned(), root]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_args_use_grok_spellings() {
        for (mode, value) in [
            (PermissionMode::Default, "default"),
            (PermissionMode::AcceptEdits, "acceptEdits"),
            (PermissionMode::Auto, "auto"),
            (PermissionMode::Plan, "plan"),
            (PermissionMode::BypassPermissions, "bypassPermissions"),
        ] {
            assert_eq!(mode.args(), ["--permission-mode", value]);
        }
    }

    #[test]
    fn rules_keep_values_intact_and_preserve_order_within_each_group() {
        let result: Vec<_> = rule_args(
            vec!["WebSearch".into(), "WebFetch".into()],
            vec!["Bash(git status *)".into(), "Read(./**)".into()],
        )
        .collect();
        assert_eq!(
            result,
            [
                "--deny",
                "WebSearch",
                "--deny",
                "WebFetch",
                "--allow",
                "Bash(git status *)",
                "--allow",
                "Read(./**)",
            ],
        );
        assert_eq!(rule_args(Vec::new(), Vec::new()).next(), None);
    }

    #[test]
    fn profile_and_external_root_each_take_one_value() {
        assert_eq!(sandbox_args("strict".into()), ["--sandbox", "strict"]);
        assert_eq!(
            add_dir_args("/opt/shared space".into()),
            ["--add-dir", "/opt/shared space"],
        );
    }
}
