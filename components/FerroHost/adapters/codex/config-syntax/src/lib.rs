//! Codex configuration paths, model defaults, approval policy, and project trust.
//! Callers choose the inputs, resolve the project and read the configuration.

mod overrides;

pub use overrides::{
    ConfigOverrideError, config_override_args, config_override_keys, parse_config_overrides,
};

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const HOME_ENV: &str = "CODEX_HOME";
const CONFIG_HOME_DIR: &str = ".codex";

/// Codex's configuration file name within its configuration directory.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Codex's default skill directory relative to the user's home.
pub const HOME_SKILLS_DIR: &str = ".codex/skills";

/// Codex's configuration directory under a caller-selected home.
pub fn default_config_home(home: &Path) -> PathBuf {
    home.join(CONFIG_HOME_DIR)
}

/// Find the nearest lexical Codex configuration directory containing a rollout.
pub fn enclosing_config_home(rollout: &Path) -> Option<&Path> {
    rollout
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == CONFIG_HOME_DIR))
}

/// Resolve the configuration directory for a launch. Relative directory inputs are
/// resolved from the caller's base. The override precedes ambient home, but an
/// explicit Codex home takes precedence over both.
pub fn launch_config_home(
    base: &Path,
    explicit: Option<&OsStr>,
    home_override: Option<&Path>,
    home: Option<&OsStr>,
) -> Result<PathBuf, &'static str> {
    let home = explicit
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_override.map(default_config_home))
        .or_else(|| {
            home.filter(|value| !value.is_empty())
                .map(|home| default_config_home(Path::new(home)))
        })
        .ok_or("Codex trust check requires CODEX_HOME or HOME to locate config.toml")?;
    Ok(base.join(home))
}

pub fn config_path(config_home: &Path) -> PathBuf {
    config_home.join(CONFIG_FILE_NAME)
}

/// Returns the default Codex configuration path under a caller-selected home.
pub fn default_home_config_path(home: &Path) -> PathBuf {
    home.join(".codex/config.toml")
}

/// The configured default model, with surrounding whitespace removed.
pub fn configured_model(config: &toml::Table) -> Option<&str> {
    nonempty_setting(config, "model")
}

/// The configured default reasoning effort, with surrounding whitespace removed.
pub fn configured_reasoning_effort(config: &toml::Table) -> Option<&str> {
    nonempty_setting(config, "model_reasoning_effort")
}

/// Read the first positive window using the historical discovery line syntax.
/// This accepts digit separators and loose text even when the file is invalid TOML.
pub fn parse_configured_context_window(text: &str) -> Option<u64> {
    for line in text.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = trimmed.strip_prefix("model_context_window") {
            let Some(after_eq) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let cleaned: String = after_eq
                .trim()
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(val) = cleaned.parse::<u64>()
                && val > 0
            {
                return Some(val);
            }
        }
    }
    None
}

fn nonempty_setting<'a>(config: &'a toml::Table, key: &str) -> Option<&'a str> {
    let value = config.get(key)?.as_str()?.trim();
    (!value.is_empty()).then_some(value)
}

/// Codex's native approval behavior for an observed approval and sandbox pair.
#[derive(Debug, PartialEq, Eq)]
pub enum ApprovalBehavior<'a> {
    Bypass,
    Automatic,
    Prompt,
    Other(&'a str),
}

pub fn approval_behavior<'a>(policy: &'a str, sandbox: Option<&str>) -> ApprovalBehavior<'a> {
    let policy = policy.trim();
    if policy.eq_ignore_ascii_case("never")
        && sandbox.is_some_and(|value| value.trim().eq_ignore_ascii_case("danger-full-access"))
    {
        ApprovalBehavior::Bypass
    } else if policy.eq_ignore_ascii_case("full-auto") {
        ApprovalBehavior::Automatic
    } else if ["on-request", "on-failure", "untrusted"]
        .iter()
        .any(|value| policy.eq_ignore_ascii_case(value))
    {
        ApprovalBehavior::Prompt
    } else {
        ApprovalBehavior::Other(policy)
    }
}

/// Read the approval behavior from a parsed Codex configuration.
pub fn configured_approval_behavior(config: &toml::Table) -> Option<ApprovalBehavior<'_>> {
    let policy = config.get("approval_policy")?.as_str()?.trim();
    if policy.is_empty() {
        return None;
    }
    let sandbox = config.get("sandbox_mode").and_then(toml::Value::as_str);
    Some(approval_behavior(policy, sandbox))
}

/// The first configured candidate determines trust, including when the entry
/// is malformed or specifies a denial. Candidate order is supplied by the caller.
pub fn trusted_project_key<'a>(
    text: &str,
    keys: impl IntoIterator<Item = &'a Path>,
) -> Result<&'a Path, String> {
    let config = text.parse::<toml::Table>().map_err(|error| {
        let at = error.span().map_or(0, |span| span.start).min(text.len());
        let line = text.as_bytes()[..at]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count()
            + 1;
        format!("is not valid TOML (line {line})")
    })?;
    let projects = config.get("projects").and_then(toml::Value::as_table);
    for key in keys {
        if let Some(entry) = key.to_str().and_then(|key| projects?.get(key)) {
            if entry.get("trust_level").and_then(toml::Value::as_str) == Some("trusted") {
                return Ok(key);
            }
            break;
        }
    }
    Err("does not trust this project".into())
}

/// Format the suggested entry using TOML's string escaping for the project path.
pub fn project_trust_entry(key: &Path) -> String {
    let key = toml::Value::String(key.display().to_string());
    format!("[projects.{key}]\ntrust_level = \"trusted\"")
}

#[cfg(test)]
mod tests {
    use super::{parse_configured_context_window, project_trust_entry, trusted_project_key};
    use std::path::Path;

    #[test]
    fn context_window_lines_keep_the_legacy_digit_scan() {
        let raw = "model_context_window_extra = 11\n\
                   # model_context_window = 22\n\
                   model_context_window = 0\n\
                   model_context_window = 18446744073709551616\n\
                   model_context_window = １２\n\
                   model_context_window\t= legacy(3_21) # 4\n\
                   model_context_window = 999\n";
        assert_eq!(parse_configured_context_window(raw), Some(321));
        assert_eq!(
            parse_configured_context_window("model_context_window = -12.5"),
            Some(125)
        );
        assert_eq!(
            parse_configured_context_window("model_context_window = # 12\nmodel_context_window 5"),
            None
        );
    }

    #[test]
    fn suggested_entry_round_trips_a_path_with_toml_quotes() {
        let key = Path::new(r#"some "project""#);
        let entry = project_trust_entry(key);
        assert_eq!(trusted_project_key(&entry, [key]), Ok(key));
    }

    #[test]
    fn parse_failure_only_reports_the_line_number() {
        let text = "# comment\n[projects]\nsecret = invalid";
        assert_eq!(
            trusted_project_key(text, [Path::new("project")]),
            Err("is not valid TOML (line 3)".into()),
        );
    }
}
