//! Read native Antigravity permission settings and render caller-selected permissions.

use std::path::{Path, PathBuf};

use ferrohost_contracts::{AutoApproval, NativePermissionSupport, Transport};
use serde_json::{Map, Value, json};

mod commands;

pub use commands::{
    CommandMatches, CommandRule, CommandSelector, ExactCommandEnumeration, MatchBudgetExceeded,
};

/// Native transports and automatic reviewer choices supported by the permission compiler.
pub const PERMISSION_SUPPORT: NativePermissionSupport =
    NativePermissionSupport::new(&[Transport::Pty], &[AutoApproval::Native]);

/// Arguments for the native accept-edits startup mode.
pub const ACCEPT_EDITS_ARGS: &[&str] = &["--mode", "accept-edits"];
/// Arguments for the native auto startup mode.
pub const AUTO_ARGS: &[&str] = &["--mode", "auto"];
/// Arguments for the native plan startup mode.
pub const PLAN_ARGS: &[&str] = &["--mode", "plan"];
/// Argument that bypasses native permission prompts.
pub const BYPASS_ARGS: &[&str] = &["--dangerously-skip-permissions"];

/// User settings under the supplied home directory.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity-cli")
        .join("settings.json")
}

/// Read the configured tool permission as written.
pub fn tool_permission(settings: &Value) -> Option<&str> {
    settings.get("toolPermission")?.as_str()
}

/// Render a permission entry for an exact command already validated by the caller.
pub fn command_entry(command: &str) -> String {
    format!("command({command})")
}

/// Render the inline settings arguments when the caller selects any native setting.
/// The caller has validated and ordered the exact commands. An absent external
/// access decision omits the field, whereas a selected false value emits it.
pub fn settings_args(
    exact_commands: &[String],
    allow_external: Option<bool>,
) -> Result<Option<[String; 2]>, serde_json::Error> {
    let mut settings = Map::new();
    if !exact_commands.is_empty() {
        let allow: Vec<_> = exact_commands
            .iter()
            .map(|command| command_entry(command))
            .collect();
        settings.insert("permissions".to_owned(), json!({ "allow": allow }));
    }
    if let Some(allowed) = allow_external {
        settings.insert("allowNonWorkspaceAccess".to_owned(), Value::Bool(allowed));
    }
    if settings.is_empty() {
        return Ok(None);
    }
    let inline_json = serde_json::to_string(&Value::Object(settings))?;
    Ok(Some(["--settings".to_owned(), inline_json]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_omit_unselected_fields_and_preserve_an_explicit_false() {
        assert_eq!(settings_args(&[], None).unwrap(), None);
        assert_eq!(
            settings_args(&[], Some(false)).unwrap().unwrap(),
            ["--settings", r#"{"allowNonWorkspaceAccess":false}"#],
        );
        assert_eq!(
            settings_args(&["git status".to_owned()], None)
                .unwrap()
                .unwrap(),
            [
                "--settings",
                r#"{"permissions":{"allow":["command(git status)"]}}"#,
            ],
        );
    }

    #[test]
    fn settings_preserve_command_order_in_compact_json() {
        let commands = ["npm test".to_owned(), "git status -s".to_owned()];
        assert_eq!(
            settings_args(&commands, Some(true)).unwrap().unwrap(),
            [
                "--settings",
                r#"{"allowNonWorkspaceAccess":true,"permissions":{"allow":["command(npm test)","command(git status -s)"]}}"#,
            ],
        );
        assert_eq!(command_entry("git status -s"), "command(git status -s)");
    }
}
