//! Pure Claude Code settings, permission rules, and inline `--settings` syntax.

use ferrohost_contracts::{AutoApproval, NativePermissionSupport, Transport};
use ferrohost_tool_permission_syntax::{Dialect, Effect, Rule, Translation, file_tool_rule};
use serde_json::{Map, Value, json};

pub use ferrohost_tool_permission_syntax::{
    BASH_TOOL_RULE, WEB_FETCH_TOOL_RULE, WEB_SEARCH_TOOL_RULE, bash_prefix_rules, bash_rule,
    mcp_rule, read_rule, web_fetch_domain_rule,
};

/// The raw default mode written in Claude's settings document.
pub fn default_permission_mode(settings: &Value) -> Option<&str> {
    settings.pointer("/permissions/defaultMode")?.as_str()
}

/// Native transports and automatic reviewer choices supported by the permission compiler.
pub const PERMISSION_SUPPORT: NativePermissionSupport =
    NativePermissionSupport::new(&[Transport::Pty, Transport::Print], &[AutoApproval::Native]);

/// Claude's project-local settings path relative to the workspace root.
pub const WORKSPACE_LOCAL_SETTINGS_PATH: &str = ".claude/settings.local.json";

/// Claude Code's skill directory relative to the user's home.
pub const HOME_SKILLS_DIR: &str = ".claude/skills";

/// Workspace globs for Claude's settings files.
pub const PROTECTED_SETTINGS_GLOBS: &[&str] =
    &[".claude/settings.json", WORKSPACE_LOCAL_SETTINGS_PATH];

/// Workspace globs for Claude's tool configuration.
pub const PROTECTED_TOOL_CONFIG_GLOBS: &[&str] = &[".claude/**", ".mcp.json"];

const WRITE_TOOLS: [&str; 1] = ["Edit"];
const RULE_DIALECT: Dialect = Dialect::new(
    &WRITE_TOOLS,
    PROTECTED_SETTINGS_GLOBS,
    PROTECTED_TOOL_CONFIG_GLOBS,
    "emulation: the vendor has no protected-path rule; Edit rules bind the file-editing tools only",
);

/// Render a native tool rule using Claude's file tools and protected paths.
pub fn render_rule(rule: Rule<'_>, effect: Effect) -> Translation {
    RULE_DIALECT.render(rule, effect)
}

/// The native permission mode selected by the caller.
#[derive(Clone, Copy)]
pub enum PermissionMode {
    Manual,
    AcceptEdits,
    Auto,
    Plan,
    BypassPermissions,
}

impl PermissionMode {
    /// Render the mode arguments, including the required launch offer for bypass mode.
    pub fn args(self) -> Vec<String> {
        let value = match self {
            Self::Manual => "manual",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        };
        let mut args = vec!["--permission-mode".to_owned(), value.to_owned()];
        if matches!(self, Self::BypassPermissions) {
            args.push("--allow-dangerously-skip-permissions".to_owned());
        }
        args
    }
}

/// Claude matches all file-editing tools with `Edit` and ignores a separate `Write` rule.
pub fn write_rules(path: &str) -> [String; 1] {
    WRITE_TOOLS.map(|tool| file_tool_rule(tool, path))
}

/// Renders already compiled permission lists as a Claude settings document.
///
/// Preserves entry order, omits empty lists, and returns `None` when every list is empty.
pub fn render_permissions_settings(
    allow: &[String],
    ask: &[String],
    deny: &[String],
) -> Result<Option<String>, String> {
    let mut permissions = Map::new();
    for (key, entries) in [("allow", allow), ("ask", ask), ("deny", deny)] {
        if !entries.is_empty() {
            permissions.insert(key.to_owned(), Value::from(entries));
        }
    }
    if permissions.is_empty() {
        return Ok(None);
    }
    let mut content = serde_json::to_string_pretty(&json!({ "permissions": permissions }))
        .map_err(|error| error.to_string())?;
    content.push('\n');
    Ok(Some(content))
}

/// Merges every Claude settings document (`contents`) and any `--settings` argument already in
/// `args` into one `--settings <json>` argument at the first existing flag or at the end.
///
/// Existing flags are removed as they are processed. On error, those removals stay in `args`.
pub fn merge_inline_settings(args: &mut Vec<String>, contents: &[&str]) -> Result<(), String> {
    let mut merged = Map::new();
    let mut at: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        let inline = if args[i] == "--settings" {
            let Some(value) = args.get(i + 1).cloned() else {
                return Err("`--settings` without a value".to_owned());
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
                    format!("an existing `--settings` argument is not inline JSON settings: {e}")
                })?;
                merge_object(&mut merged, object, "")?;
                at.get_or_insert(i);
            }
            None => i += 1,
        }
    }
    for content in contents {
        let object = settings_object(content)
            .map_err(|e| format!("the compiled Claude settings are not a JSON object: {e}"))?;
        merge_object(&mut merged, object, "")?;
    }
    let json = serde_json::to_string(&Value::Object(merged)).map_err(|e| e.to_string())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_claude_compatible_rules_with_exact_spellings() {
        assert_eq!(read_rule("./src/**/*.rs"), "Read(./src/**/*.rs)");
        assert_eq!(
            read_rule("//opt/shared space/**"),
            "Read(//opt/shared space/**)"
        );
        assert_eq!(BASH_TOOL_RULE, "Bash");
        assert_eq!(bash_rule("cargo test *"), "Bash(cargo test *)");
        assert_eq!(
            bash_prefix_rules(&["git".into(), "status".into()]),
            ["Bash(git status)", "Bash(git status *)"]
        );
        assert_eq!(bash_prefix_rules(&[]), ["Bash()", "Bash( *)"]);
        assert_eq!(WEB_FETCH_TOOL_RULE, "WebFetch");
        assert_eq!(WEB_SEARCH_TOOL_RULE, "WebSearch");
        assert_eq!(
            web_fetch_domain_rule("example.com"),
            "WebFetch(domain:example.com)"
        );
        assert_eq!(mcp_rule("repo-tools", None), "mcp__repo-tools");
        assert_eq!(
            mcp_rule("repo-tools", Some("read_file")),
            "mcp__repo-tools__read_file"
        );
    }

    #[test]
    fn empty_permissions_have_no_native_document() {
        assert_eq!(render_permissions_settings(&[], &[], &[]).unwrap(), None);
    }

    #[test]
    fn renders_native_permissions_with_exact_bytes() {
        let allow = [
            "Read(z)".to_owned(),
            "Read(a)".to_owned(),
            "Read(z)".to_owned(),
        ];
        let deny = ["Bash(\"quoted\"\\path\nnext)".to_owned()];
        let expected = r#"{
  "permissions": {
    "allow": [
      "Read(z)",
      "Read(a)",
      "Read(z)"
    ],
    "deny": [
      "Bash(\"quoted\"\\path\nnext)"
    ]
  }
}
"#;
        assert_eq!(
            render_permissions_settings(&allow, &[], &deny)
                .unwrap()
                .as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn rendered_permissions_merge_into_inline_settings() {
        let mut args = vec![r#"--settings={"permissions":{"allow":["Read"]}}"#.to_owned()];
        let contents = render_permissions_settings(
            &["Read".to_owned(), "Edit".to_owned()],
            &["Bash".to_owned()],
            &["WebFetch".to_owned()],
        )
        .unwrap()
        .unwrap();
        merge_inline_settings(&mut args, &[&contents]).unwrap();
        assert_eq!(
            args,
            [
                "--settings",
                r#"{"permissions":{"allow":["Read","Edit"],"ask":["Bash"],"deny":["WebFetch"]}}"#,
            ]
        );
    }

    #[test]
    fn merges_multiple_documents_into_a_new_settings_argument() {
        let mut args = vec!["--resume".into(), "session-id".into()];
        merge_inline_settings(
            &mut args,
            &[
                r#"{"permissions":{"allow":["Read","Edit"]},"model":"sonnet"}"#,
                r#"{"permissions":{"allow":["Read","Bash"]},"model":"sonnet","env":{"A":"1"}}"#,
            ],
        )
        .unwrap();
        assert_eq!(
            args,
            [
                "--resume",
                "session-id",
                "--settings",
                r#"{"env":{"A":"1"},"model":"sonnet","permissions":{"allow":["Read","Edit","Bash"]}}"#,
            ]
        );
    }
}
