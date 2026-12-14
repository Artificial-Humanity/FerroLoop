use std::fs;
use std::path::Path;

use ferrohost_adapter_support::settings::{FinalLink, SettingsFile, read_settings};
use ferrohost_adapter_support::settings_file;
use ferrohost_claude_settings_syntax::merge_inline_settings;
use ferrohost_contracts::{Doctor, VendorDoctorContext, VendorUpdateStatus, valid_release_version};
use serde_json::Value;

const SETTINGS_JSON: SettingsFile = settings_file!("settings.json");
const MANAGED_SETTINGS_JSON: SettingsFile = settings_file!("managed-settings.json");
const MANAGED_SETTINGS_D: SettingsFile = settings_file!("managed-settings.d");

/// Passive version evidence and CLI update policy for Claude Code.
#[derive(Debug)]
pub struct ClaudeVersionAdapter {
    merge_settings: fn(&mut Vec<String>, &str) -> Result<(), String>,
}

impl Default for ClaudeVersionAdapter {
    fn default() -> Self {
        Self::new(|args, settings| {
            // Preserve the stock Doctor diagnostic for conflicts in compiled launch settings.
            merge_inline_settings(args, &[settings])
                .map_err(|error| format!("internal safety audit failed: {error}"))
        })
    }
}

impl ClaudeVersionAdapter {
    /// Compose the update policy with the caller's merge for already compiled Claude settings.
    pub const fn new(merge_settings: fn(&mut Vec<String>, &str) -> Result<(), String>) -> Self {
        Self { merge_settings }
    }

    /// Merges the hosted payload into the existing inline JSON `--settings` options.
    /// Pass the arguments without the executable or any arguments after `--`.
    /// Returns `Ok(false)` without changing the arguments if settings are absent or use a file.
    /// Returns the merger's error with context if the settings disagree.
    pub fn merge_hosted_settings(&self, options: &mut Vec<String>) -> Result<bool, String> {
        let mut values = Vec::new();
        let mut i = 0;
        while i < options.len() {
            if options[i] == "--settings" {
                values.push(options.get(i + 1).map(String::as_str));
                i += 2;
            } else {
                if let Some(value) = options[i].strip_prefix("--settings=") {
                    values.push(Some(value));
                }
                i += 1;
            }
        }
        let inline = |value: &Option<&str>| {
            value.is_some_and(|v| serde_json::from_str::<serde_json::Map<_, _>>(v).is_ok())
        };
        if values.is_empty() || !values.iter().all(inline) {
            return Ok(false);
        }
        (self.merge_settings)(options, CLAUDE_HOSTED_SETTINGS)
            .map(|()| true)
            .map_err(|e| format!("the launch settings disagree with the hosted settings: {e}"))
    }
}

impl Doctor for ClaudeVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "claude"
    }

    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        Some(CLAUDE_AUTO_UPDATE_DISABLED)
    }

    /// Keeps the environment switch and also passes it with `--settings`, which outranks the
    /// project, local and user settings files. A settings file `env` value replaces the same
    /// variable from the launching environment, so the switch alone can be undone by any of
    /// those files. Only managed settings outrank `--settings`.
    ///
    /// When argv already has an inline JSON `--settings` before any `--` (a launch permission's
    /// rules), the hosted settings are merged into it ([`Self::merge_hosted_settings`]), so the argv
    /// still holds exactly one. A `--settings` that names a file is left alone and no second
    /// one is added, because Claude does not document how two such flags combine; that launch
    /// relies on the environment switch only, as does one whose settings disagree with the
    /// hosted ones (a launch the Hub refuses before it is built). The policy is idempotent.
    fn apply_cli_update_policy(&self, argv: &mut Vec<String>, env: &mut Vec<(String, String)>) {
        let (name, value) = CLAUDE_AUTO_UPDATE_DISABLED;
        env.retain(|(key, _)| key != name);
        env.push((name.into(), value.into()));
        if argv.is_empty() {
            return;
        }
        let end = argv
            .iter()
            .skip(1)
            .position(|arg| arg == "--")
            .map_or(argv.len(), |at| at + 1);
        let has_settings = argv[1..end]
            .iter()
            .any(|arg| arg == "--settings" || arg.starts_with("--settings="));
        if !has_settings {
            argv.splice(1..1, ["--settings".into(), CLAUDE_HOSTED_SETTINGS.into()]);
            return;
        }
        let mut options = argv[1..end].to_vec();
        if let Ok(true) = self.merge_hosted_settings(&mut options) {
            argv.splice(1..end, options);
        }
    }

    /// Refuses a command whose inline `--settings` disagrees with the hosted settings
    /// ([`Self::merge_hosted_settings`]): the update policy would otherwise leave it without them.
    fn check_cli_update_policy(&self, argv: &[String]) -> Result<(), String> {
        let Some(options) = argv.get(1..) else {
            return Ok(());
        };
        let end = options
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(options.len());
        self.merge_hosted_settings(&mut options[..end].to_vec())
            .map(|_| ())
    }

    /// Each control follows Claude's documented settings precedence, highest first: the
    /// file-based managed settings (`managed-settings.json`, then the `managed-settings.d`
    /// drop-ins in name order), the `env` block of the user `settings.json` (in
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`), then the process environment. The first
    /// source that sets a control decides it. A source above that cannot be read or fails
    /// validation leaves the control unknown. Either control disabling updates disables them.
    ///
    /// Project and local settings files are not read, because they depend on the working
    /// directory. Remote server-managed settings from claude.ai cannot be observed passively,
    /// and the MDM or OS policy (macOS configuration profile, Windows registry) is not read.
    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let managed = managed_settings_env(&context.system_dir(CLAUDE_MANAGED_DIR));
        let user = match context.config_home("CLAUDE_CONFIG_DIR", ".claude") {
            Some(dir) => read_settings(
                &dir.join("settings.json"),
                &SETTINGS_JSON,
                FinalLink::Refuse,
                ClaudeSettingsEnv::parse,
            ),
            None => Err("config directory unavailable"),
        };
        claude_update_status(
            CLAUDE_UPDATE_CONTROLS
                .into_iter()
                .enumerate()
                .map(|(index, key)| {
                    [&managed, &user]
                        .into_iter()
                        .find_map(|source| match source {
                            Err(reason) => Some(Err(*reason)),
                            Ok(env) => env.0[index]
                                .as_deref()
                                .map(|value| claude_update_switch(Some(value))),
                        })
                        .unwrap_or_else(|| {
                            context
                                .var(key)
                                .map_or(Ok(None), |value| claude_update_switch(value.to_str()))
                        })
                }),
        )
    }

    /// Hosted launches carry [`CLAUDE_HOSTED_SETTINGS`] with `--settings`, so only the
    /// file-based managed settings can override it. Updates stay disabled unless a managed
    /// file sets `DISABLE_AUTOUPDATER` to a value that keeps them. A managed file that cannot
    /// be read or fails validation is unknown. Remote server-managed settings from claude.ai
    /// and the MDM or OS policy (macOS configuration profile, Windows registry) also outrank
    /// `--settings`, but Doctor does not read them.
    fn hosted_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let managed = managed_settings_env(&context.system_dir(CLAUDE_MANAGED_DIR));
        let hosted = ClaudeSettingsEnv::parse(CLAUDE_HOSTED_SETTINGS).unwrap_or_default();
        claude_update_status((0..CLAUDE_UPDATE_CONTROLS.len()).map(|index| {
            let managed = managed.as_ref().map_err(|reason| *reason)?;
            managed.0[index]
                .as_deref()
                .or(hosted.0[index].as_deref())
                .map_or(Ok(None), |value| claude_update_switch(Some(value)))
        }))
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        if !executable.is_absolute()
            || !executable
                .parent()?
                .ends_with(".local/share/claude/versions")
        {
            return None;
        }
        let version = executable.file_name()?.to_str()?;
        let version = version.strip_suffix(".exe").unwrap_or(version);
        valid_release_version(version).map(str::to_owned)
    }
}

const CLAUDE_AUTO_UPDATE_DISABLED: (&str, &str) = ("DISABLE_AUTOUPDATER", "1");

/// The inline `--settings` document that disables the updater on hosted commands.
pub const CLAUDE_HOSTED_SETTINGS: &str = r#"{"env":{"DISABLE_AUTOUPDATER":"1"}}"#;

/// Claude's documented system directory for file-based managed settings on this platform.
#[cfg(target_os = "macos")]
pub const CLAUDE_MANAGED_DIR: &str = "/Library/Application Support/ClaudeCode";
/// Claude's documented system directory for file-based managed settings on this platform.
#[cfg(windows)]
pub const CLAUDE_MANAGED_DIR: &str = r"C:\Program Files\ClaudeCode";
/// Claude's documented system directory for file-based managed settings on this platform.
#[cfg(not(any(target_os = "macos", windows)))]
pub const CLAUDE_MANAGED_DIR: &str = "/etc/claude-code";

/// More `managed-settings.d` drop-ins than this leave the managed settings unknown.
const MAX_MANAGED_DROP_INS: usize = 64;

/// More `managed-settings.d` entries of any kind than this leave the managed settings
/// unknown, so a directory full of other files is not walked without limit.
const MAX_MANAGED_DIR_ENTRIES: usize = 256;

/// Either control disabling updates disables them. Otherwise an unknown control, in
/// control order, gives its reason.
fn claude_update_status(
    controls: impl IntoIterator<Item = Result<Option<bool>, &'static str>>,
) -> VendorUpdateStatus {
    let mut unknown = None;
    for control in controls {
        match control {
            Ok(Some(true)) => return VendorUpdateStatus::Disabled,
            Ok(_) => {}
            Err(reason) => unknown = unknown.or(Some(reason)),
        }
    }
    unknown.map_or(VendorUpdateStatus::Enabled, VendorUpdateStatus::Unknown)
}

/// The update controls set by the file-based managed settings in `dir`: `managed-settings.json`
/// first, then each `*.json` drop-in in `managed-settings.d` (hidden files skipped) in name
/// order, a later file replacing an earlier value. A missing file or directory sets nothing.
/// Like Claude, a symlinked managed file is followed, and a link whose target is missing is a
/// missing file. The target must still be a regular file.
fn managed_settings_env(dir: &Path) -> Result<ClaudeSettingsEnv, &'static str> {
    let mut merged = read_settings(
        &dir.join("managed-settings.json"),
        &MANAGED_SETTINGS_JSON,
        FinalLink::Follow,
        parse_managed_settings,
    )?;
    let drop_ins = dir.join("managed-settings.d");
    let entries = match fs::read_dir(&drop_ins) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(merged),
        Err(_) => return Err(MANAGED_SETTINGS_D.unreadable),
    };
    let mut names = Vec::new();
    for (visited, entry) in entries.enumerate() {
        if visited == MAX_MANAGED_DIR_ENTRIES {
            return Err("managed-settings.d has too many entries");
        }
        let name = entry
            .map_err(|_| MANAGED_SETTINGS_D.unreadable)?
            .file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b".") || !bytes.ends_with(b".json") {
            continue;
        }
        if names.len() == MAX_MANAGED_DROP_INS {
            return Err("managed-settings.d has too many files");
        }
        names.push(name);
    }
    names.sort();
    for name in names {
        let env = read_settings(
            &drop_ins.join(name),
            &MANAGED_SETTINGS_D,
            FinalLink::Follow,
            parse_managed_settings,
        )?;
        for (slot, value) in merged.0.iter_mut().zip(env.0) {
            if value.is_some() {
                *slot = value;
            }
        }
    }
    Ok(merged)
}

/// Claude reads an empty managed settings file as `{}`.
fn parse_managed_settings(source: &str) -> Option<ClaudeSettingsEnv> {
    if source.trim().is_empty() {
        Some(ClaudeSettingsEnv::default())
    } else {
        ClaudeSettingsEnv::parse(source)
    }
}

/// Update controls Claude Code honours in its environment, in [`ClaudeSettingsEnv`] order.
const CLAUDE_UPDATE_CONTROLS: [&str; 2] = [CLAUDE_AUTO_UPDATE_DISABLED.0, "DISABLE_UPDATES"];

/// `Ok(Some(true))` disables updates, `Ok(Some(false))` explicitly keeps them, and
/// `Ok(None)` is unset. Other values are unknown rather than guessed.
fn claude_update_switch(value: Option<&str>) -> Result<Option<bool>, &'static str> {
    let Some(value) = value else {
        return Err("unrecognised value");
    };
    if value.is_empty() {
        Ok(None)
    } else if value == "1" || value.eq_ignore_ascii_case("true") {
        Ok(Some(true))
    } else if value == "0" || value.eq_ignore_ascii_case("false") {
        Ok(Some(false))
    } else {
        Err("unrecognised value")
    }
}

/// The [`CLAUDE_UPDATE_CONTROLS`] values in the `env` block of a Claude settings document.
#[derive(Default)]
struct ClaudeSettingsEnv([Option<String>; 2]);

impl ClaudeSettingsEnv {
    /// Claude requires an object whose `env` maps names to strings. Anything else is
    /// invalid, because Claude may then ignore the file or the block.
    fn parse(source: &str) -> Option<Self> {
        let Value::Object(mut settings) = serde_json::from_str::<Value>(source).ok()? else {
            return None;
        };
        let env = match settings.remove("env") {
            None => return Some(Self::default()),
            Some(Value::Object(env)) => env,
            Some(_) => return None,
        };
        if !env.values().all(Value::is_string) {
            return None;
        }
        Some(Self(CLAUDE_UPDATE_CONTROLS.map(|key| {
            env.get(key).and_then(Value::as_str).map(str::to_owned)
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VendorUpdateStatus::{Disabled, Enabled, Unknown};

    const ADAPTER: ClaudeVersionAdapter = ClaudeVersionAdapter::new(|_, _| Ok(()));

    #[test]
    fn hosted_policy_inserts_settings_before_the_separator_once() {
        let mut argv = ["claude", "--", "--settings", "external.json"]
            .map(str::to_owned)
            .to_vec();
        let mut env = [
            ("DISABLE_AUTOUPDATER".into(), "0".into()),
            ("TERM".into(), "xterm".into()),
            ("DISABLE_AUTOUPDATER".into(), "false".into()),
        ]
        .to_vec();

        ADAPTER.apply_cli_update_policy(&mut argv, &mut env);
        ADAPTER.apply_cli_update_policy(&mut argv, &mut env);

        assert_eq!(
            argv,
            [
                "claude",
                "--settings",
                CLAUDE_HOSTED_SETTINGS,
                "--",
                "--settings",
                "external.json",
            ]
        );
        assert_eq!(
            env,
            [
                ("TERM".into(), "xterm".into()),
                ("DISABLE_AUTOUPDATER".into(), "1".into())
            ]
        );
    }

    #[test]
    fn hosted_policy_passes_only_inline_options_and_the_payload_to_the_merger() {
        let adapter = ClaudeVersionAdapter::new(|options, settings| {
            assert_eq!(settings, CLAUDE_HOSTED_SETTINGS);
            assert_eq!(
                options,
                &["--settings={}", "--settings", "{\"custom\":true}"]
            );
            *options = ["--settings", r#"{"stub":"merged"}"#]
                .map(str::to_owned)
                .to_vec();
            Ok(())
        });
        let mut argv = [
            "claude",
            "--settings={}",
            "--settings",
            "{\"custom\":true}",
            "--",
            "--settings",
            "external.json",
        ]
        .map(str::to_owned)
        .to_vec();

        assert_eq!(adapter.check_cli_update_policy(&argv), Ok(()));
        adapter.apply_cli_update_policy(&mut argv, &mut Vec::new());
        assert_eq!(
            argv,
            [
                "claude",
                "--settings",
                r#"{"stub":"merged"}"#,
                "--",
                "--settings",
                "external.json"
            ]
        );
    }

    #[test]
    fn stock_merger_uses_native_settings_syntax_and_preserves_conflict_diagnostics() {
        let adapter = ClaudeVersionAdapter::default();
        let mut options = [
            "--model",
            "opus",
            r#"--settings={"permissions":{"allow":["Read"]}}"#,
            "--settings",
            r#"{"permissions":{"allow":["Read","Write"]}}"#,
            "prompt",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(adapter.merge_hosted_settings(&mut options), Ok(true));
        assert_eq!(&options[..3], ["--model", "opus", "--settings"]);
        assert_eq!(&options[4..], ["prompt"]);
        let merged: Value = serde_json::from_str(&options[3]).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({
                "env": {"DISABLE_AUTOUPDATER": "1"},
                "permissions": {"allow": ["Read", "Write"]},
            })
        );

        let mut conflicting = [
            "--settings={}",
            "--model",
            "opus",
            "--settings",
            r#"{"env":{"DISABLE_AUTOUPDATER":"0"}}"#,
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            adapter.merge_hosted_settings(&mut conflicting),
            Err(concat!(
                "the launch settings disagree with the hosted settings: ",
                "internal safety audit failed: two settings disagree on `env.DISABLE_AUTOUPDATER`"
            )
            .into())
        );
        assert_eq!(conflicting, ["--model", "opus"]);
    }

    #[test]
    fn hosted_policy_keeps_non_inline_or_conflicting_arguments() {
        let adapter = ClaudeVersionAdapter::new(|options, _| {
            options.clear();
            Err("conflicting env value".into())
        });
        for options in [
            &["--settings", "external.json"][..],
            &["--settings", "[]"],
            &["--settings"],
            &["--settings={}", "--settings=external.json"],
        ] {
            let mut options: Vec<String> =
                options.iter().map(|option| (*option).to_owned()).collect();
            let original = options.clone();
            assert_eq!(adapter.merge_hosted_settings(&mut options), Ok(false));
            assert_eq!(options, original);
        }

        let mut argv = ["claude", "--settings={}"].map(str::to_owned).to_vec();
        assert_eq!(
            adapter.check_cli_update_policy(&argv),
            Err(
                "the launch settings disagree with the hosted settings: conflicting env value"
                    .into()
            )
        );
        let mut env = Vec::new();
        adapter.apply_cli_update_policy(&mut argv, &mut env);
        assert_eq!(argv, ["claude", "--settings={}"]);
        assert_eq!(env, [("DISABLE_AUTOUPDATER".into(), "1".into())]);
    }

    #[test]
    fn update_controls_follow_managed_drop_ins_user_settings_and_environment() {
        let root = tempfile::tempdir().unwrap();
        let context = VendorDoctorContext {
            home: Some(root.path()),
            path: None,
            env: &|key| (key == "DISABLE_AUTOUPDATER").then(|| "true".into()),
            system_root: Some(root.path()),
        };
        let user = root.path().join(".claude/settings.json");
        let managed = context.system_dir(CLAUDE_MANAGED_DIR);
        let drop_ins = managed.join("managed-settings.d");
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::create_dir_all(&drop_ins).unwrap();

        assert_eq!(ADAPTER.configured_cli_updates(&context), Disabled);
        fs::write(&user, r#"{"env":{"DISABLE_AUTOUPDATER":"0"}}"#).unwrap();
        assert_eq!(ADAPTER.configured_cli_updates(&context), Enabled);
        assert_eq!(ADAPTER.hosted_cli_updates(&context), Disabled);

        fs::write(
            managed.join("managed-settings.json"),
            r#"{"env":{"DISABLE_AUTOUPDATER":"0"}}"#,
        )
        .unwrap();
        assert_eq!(ADAPTER.hosted_cli_updates(&context), Enabled);
        fs::write(
            drop_ins.join("20-enable.json"),
            r#"{"env":{"DISABLE_AUTOUPDATER":"0"}}"#,
        )
        .unwrap();
        fs::write(
            drop_ins.join("10-disable.json"),
            r#"{"env":{"DISABLE_AUTOUPDATER":"1"}}"#,
        )
        .unwrap();
        assert_eq!(ADAPTER.configured_cli_updates(&context), Enabled);
        assert_eq!(ADAPTER.hosted_cli_updates(&context), Enabled);
        fs::remove_file(drop_ins.join("20-enable.json")).unwrap();
        assert_eq!(ADAPTER.configured_cli_updates(&context), Disabled);
        assert_eq!(ADAPTER.hosted_cli_updates(&context), Disabled);
    }

    #[test]
    fn native_version_requires_an_absolute_install_path_and_semver() {
        let root = tempfile::tempdir().unwrap();
        let versions = root.path().join(".local/share/claude/versions");
        for (name, version) in [("2.1.332", "2.1.332"), ("2.2.1-beta.1.exe", "2.2.1-beta.1")] {
            assert_eq!(
                ADAPTER
                    .version_from_executable(&versions.join(name))
                    .as_deref(),
                Some(version)
            );
        }
        for path in [
            versions.join("2.1"),
            root.path().join("2.1.332"),
            ".local/share/claude/versions/2.1.332".into(),
        ] {
            assert_eq!(ADAPTER.version_from_executable(&path), None);
        }
    }

    #[test]
    fn update_status_reports_the_first_unknown_reason() {
        assert_eq!(
            claude_update_status([
                Err("managed-settings.json failed validation"),
                Ok(None),
                Err("settings.json unreadable"),
            ]),
            Unknown("managed-settings.json failed validation")
        );
        assert_eq!(
            claude_update_status([Ok(Some(false)), Err("unrecognised value")]),
            Unknown("unrecognised value")
        );
    }

    #[test]
    fn update_status_disabling_control_outranks_an_earlier_unknown() {
        assert_eq!(
            claude_update_status([Err("unrecognised value"), Ok(Some(true))]),
            Disabled
        );
        assert_eq!(claude_update_status([Ok(Some(false)), Ok(None)]), Enabled);
    }
}
