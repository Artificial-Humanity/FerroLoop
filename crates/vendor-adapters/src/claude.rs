//! Slice 4b: Concrete [`VendorHostAdapter`] implementation for Anthropic Claude Code (`claude`).
//!
//! Enforces:
//! - `--remote-control` placed **before** `--enable-auto-mode` so Commander.js
//!   `--remote-control [name]` never consumes a trailing positional `<prompt>` when `model` and
//!   `thinking_effort` are both `None`.
//! - Explicit session-ID binding on launch (`--session-id <uuid>` and `--name <DisplayName>` when
//!   bound) and resume (`--resume <vendor_session_id>`), preserving genuine project/worktree `cwd`
//!   without mutating global `~/.claude/settings.json` and forbidding `--continue` or
//!   newest-by-`mtime` scanning in shared directories.
//! - Exact-session `.jsonl` transcript lookup and tail repair, and session-scoped `archive`
//!   teardown strictly by `vendor_session_id`.

use std::fs;
use std::path::{Path, PathBuf};

use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, AttachOrResumeRequest, Catalog, ColourToken, ConfigEffectiveScope,
    Launch, ModelOption, Provenance, Session, TeardownOutcome, TeardownTarget, VendorAdapterError,
    VendorCatalog, VendorConfigSpec, VendorHostAdapter, VendorLaunchPlan, VendorLaunchRequest,
    estimate_claude_post_compaction_context, find_claude_active_session_transcript_path,
    find_claude_session_transcript_path, repair_claude_session_transcript_tail,
    validate_claude_session_id,
};
use serde_json::Value;

use fl_core::{VendorDoctorContext, VendorUpdateStatus};

use crate::doctor::{
    FinalLink, MANAGED_SETTINGS_D, MANAGED_SETTINGS_JSON, SETTINGS_JSON, read_settings,
};

pub use fl_core::PostCompactionContext as ClaudePostCompactionContext;

/// Supported effort levels accepted by `claude --effort <level>`.
pub const CLAUDE_SUPPORTED_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Concrete [`VendorHostAdapter`] for Anthropic Claude Code (`claude`).
#[derive(Debug, Clone, Default)]
pub struct ClaudeHostAdapter;

impl ClaudeHostAdapter {
    pub fn new() -> Self {
        Self
    }

    /// Resolve the `claude` binary path using `FL_WIRE_CLAUDE_BIN`, `<home>/.local/bin/claude`,
    /// or `"claude"`.
    pub fn resolve_binary(&self, home_dir: Option<&Path>) -> String {
        if let Some(var) = self.binary_env_var()
            && let Ok(val) = std::env::var(var)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let default_bin = self.default_binary();
        let resolved_home = home_dir
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        if let Some(h) = resolved_home {
            let candidate = h.join(".local").join("bin").join(default_bin);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
        default_bin.to_string()
    }

    /// Locate the exact `<session-uuid>.jsonl` transcript file under `<home_dir>/.claude/projects/`
    /// (or `<home_dir>/.claude/archived/`).
    ///
    /// Never scans by newest `mtime`; only matches the exact `<vendor_session_id>.jsonl` filename.
    pub fn find_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        find_claude_session_transcript_path(home_dir, vendor_session_id, true)
    }

    /// Locate the active `<session-uuid>.jsonl` transcript file strictly under
    /// `<home_dir>/.claude/projects/*/` (deterministic sorted subdirectory order; never searches
    /// `.claude/archived/` and never scans by newest `mtime`).
    pub fn find_active_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        find_claude_active_session_transcript_path(home_dir, vendor_session_id)
    }

    /// Inspect only the final non-empty line of `<session-uuid>.jsonl` and truncate any torn
    /// trailing non-JSON write back to the last complete valid JSON line.
    ///
    /// Complete JSONL transcripts—including dangling `tool_use` turns (`stop_reason: "tool_use"`)
    /// and unarchived `SIGKILL` transcripts—are left 100% untouched (`Ok(0)`).
    pub fn repair_session_transcript_tail(
        &self,
        transcript_path: &Path,
    ) -> Result<usize, VendorAdapterError> {
        repair_claude_session_transcript_tail(transcript_path)
    }

    /// Estimate post-compaction active context tokens, conversational byte volume, latest real
    /// model ID, normalized turn count, and persisted Remote Control `bridgeSessionId`.
    pub fn estimate_post_compaction_context(
        &self,
        transcript_path: &Path,
    ) -> Result<ClaudePostCompactionContext, VendorAdapterError> {
        estimate_claude_post_compaction_context(transcript_path)
    }
}

/// Split a trailing context-window tag (`[1m]`, `[200k]`: one to four ASCII digits followed by
/// lowercase `k` or `m`) off a model ID.
pub fn split_window_tag(id: &str) -> Option<(&str, &str)> {
    let open = id.rfind('[')?;
    let (base, tag) = id.split_at(open);
    let inner = tag.strip_prefix('[')?.strip_suffix(']')?;
    let bytes = inner.as_bytes();
    let (&unit, digits) = bytes.split_last()?;
    let valid = matches!(unit, b'k' | b'm')
        && (1..=4).contains(&digits.len())
        && digits.iter().all(u8::is_ascii_digit);
    valid.then_some((base, tag))
}

/// `true` for `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
pub fn is_plain_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Normalize a requested Claude model ID, allowing plain model IDs with an optional trailing
/// `[1m]` or `[200k]` context-window tag (for example `opus[1m]`, `claude-sonnet-4-5[200k]`).
pub fn normalize_plain_model(requested: Option<&str>) -> Option<String> {
    let id = requested?.trim();
    if id.is_empty() {
        return None;
    }
    let base = split_window_tag(id).map_or(id, |(base, _)| base);
    is_plain_model_id(base).then(|| id.to_string())
}

/// Normalize a requested thinking-effort token when it is a safe plain token (`<= 32` chars).
pub fn plain_thinking_level(level: Option<&str>) -> Option<String> {
    let trimmed = level?.trim();
    if trimmed.is_empty() || trimmed.len() > 32 || !is_plain_model_id(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if CLAUDE_SUPPORTED_EFFORTS.contains(&lower.as_str()) {
        Some(lower)
    } else {
        Some(trimmed.to_string())
    }
}

/// Format a positional prompt argument so leading-dash prompts cannot be parsed as CLI flags.
pub fn safe_positional_prompt(prompt: &str) -> String {
    if prompt.starts_with('-') {
        format!("Prompt: {prompt}")
    } else {
        prompt.to_string()
    }
}

fn validate_required_session_id<'a>(
    raw: &'a str,
    operation: &str,
) -> Result<&'a str, VendorAdapterError> {
    validate_claude_session_id(raw, operation)
}

/// Convert a persona identifier (`"ferris"`, `"kayla"`) into a capitalized display name
/// (`"Ferris"`, `"Kayla"`) for `claude --name <DisplayName>`.
pub fn display_name_for_persona(persona: &str) -> Option<String> {
    let trimmed = persona.trim();
    if trimmed.is_empty() || !is_plain_model_id(trimmed) {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    let mut out = String::with_capacity(trimmed.len());
    out.push(first.to_ascii_uppercase());
    out.push_str(chars.as_str());
    Some(out)
}

fn build_claude_launch_env(persona: &str, home_dir: Option<&Path>) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let trimmed_persona = persona.trim();
    if !trimmed_persona.is_empty() {
        env.push(("AGENT_PERSONA".to_string(), trimmed_persona.to_string()));
    }
    let resolved_home = home_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if let Some(h) = resolved_home {
        let local_bin = h.join(".local").join("bin");
        let current = std::env::var("PATH").unwrap_or_default();
        let path_val = if std::env::split_paths(&current).any(|entry| entry == local_bin) {
            current
        } else if current.is_empty() {
            format!("{}:/usr/local/bin:/usr/bin:/bin", local_bin.display())
        } else {
            format!("{}:{current}", local_bin.display())
        };
        env.push(("PATH".to_string(), path_val));
    }
    env
}

impl fl_core::VendorVersionAdapter for ClaudeHostAdapter {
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
    /// rules), the hosted settings are merged into it ([`merge_hosted_settings`]), so the argv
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
        if let Ok(true) = merge_hosted_settings(&mut options) {
            argv.splice(1..end, options);
        }
    }

    /// Refuses a command whose inline `--settings` disagrees with the hosted settings
    /// ([`merge_hosted_settings`]): the update policy would otherwise leave it without them.
    fn check_cli_update_policy(&self, argv: &[String]) -> Result<(), String> {
        let Some(options) = argv.get(1..) else {
            return Ok(());
        };
        let end = options
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(options.len());
        merge_hosted_settings(&mut options[..end].to_vec()).map(|_| ())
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
        crate::valid_release_version(version).map(str::to_owned)
    }
}

const CLAUDE_AUTO_UPDATE_DISABLED: (&str, &str) = ("DISABLE_AUTOUPDATER", "1");

/// The inline `--settings` document for hosted commands: [`CLAUDE_AUTO_UPDATE_DISABLED`] in
/// an `env` block.
pub const CLAUDE_HOSTED_SETTINGS: &str = r#"{"env":{"DISABLE_AUTOUPDATER":"1"}}"#;

/// Merges [`CLAUDE_HOSTED_SETTINGS`] into the inline JSON `--settings` of `options` (Claude
/// arguments without the executable and without anything after `--`), with the launch
/// permission merge ([`fl_core::permissions::merge_claude_settings`]), so they hold one
/// `--settings` carrying both. `Ok(false)`, unchanged: `options` has no `--settings`, or one
/// that is not an inline JSON object (a settings file). `Err`: a value of the existing settings
/// disagrees with the hosted ones; it is refused, never overwritten.
pub fn merge_hosted_settings(options: &mut Vec<String>) -> Result<bool, String> {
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
    fl_core::permissions::merge_claude_settings(options, CLAUDE_HOSTED_SETTINGS)
        .map(|()| true)
        .map_err(|e| format!("the launch settings disagree with the hosted settings: {e}"))
}

/// Claude's documented system directory for file-based managed settings on this platform.
#[cfg(target_os = "macos")]
pub(crate) const CLAUDE_MANAGED_DIR: &str = "/Library/Application Support/ClaudeCode";
#[cfg(windows)]
pub(crate) const CLAUDE_MANAGED_DIR: &str = r"C:\Program Files\ClaudeCode";
#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) const CLAUDE_MANAGED_DIR: &str = "/etc/claude-code";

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

impl Adapter for ClaudeHostAdapter {
    fn vendor_id(&self) -> &'static str {
        "claude"
    }
}

/// Efforts of `claude-haiku-4-5`. There is no per-model evidence that it accepts `xhigh` or
/// `max`, so it offers only the three levels every Claude model takes.
const CLAUDE_HAIKU_EFFORTS: &[&str] = &["low", "medium", "high"];

/// Claude models FerroDeck and the Hub offer today, with their context windows (1M tokens for
/// Claude 5.x and 200k for earlier majors, as the Hub's Claude window rule assumes) and efforts.
const CLAUDE_BUILT_IN_MODELS: [(&str, u64, &[&str]); 3] = [
    ("claude-opus-5-5", 1_000_000, CLAUDE_SUPPORTED_EFFORTS),
    ("claude-sonnet-5-5", 1_000_000, CLAUDE_SUPPORTED_EFFORTS),
    ("claude-haiku-4-5", 200_000, CLAUDE_HAIKU_EFFORTS),
];

/// Built in only (phase 2): Claude Code writes no model list that FerroLoop can read, so
/// [`Catalog::catalog`] keeps its default and returns [`Catalog::built_in`]. No model is the
/// default, because Claude Code chooses it from the account.
///
/// `default_effort` is `None` on purpose: a launch sends no effort unless one is chosen, so the
/// CLI's own default applies. FerroDeck's old "High — Default" label is not carried over,
/// because FerroLoop does not know which level the CLI picks.
impl Catalog for ClaudeHostAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Claude Code CLI".to_owned(),
            colour: ColourToken::Orange,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        VendorCatalog {
            models: CLAUDE_BUILT_IN_MODELS
                .into_iter()
                .map(|(id, window, levels)| ModelOption {
                    id: id.to_owned(),
                    label: None,
                    is_default: false,
                    efforts: crate::catalog_common::efforts(levels),
                    default_effort: None,
                    effort_required: false,
                    context_window: Some(window),
                    selectable_windows: Vec::new(),
                })
                .collect(),
            models_source: Provenance::built_in(),
            permission_modes: crate::catalog_common::permission_modes_for(
                fl_core::permissions::Vendor::Claude,
            ),
            permission_presets: crate::catalog_common::default_presets(
                fl_core::permissions::Vendor::Claude,
            ),
            permission_source: Provenance::built_in(),
        }
    }
}

impl Launch for ClaudeHostAdapter {
    fn default_binary(&self) -> &str {
        "claude"
    }

    fn prepare_launch(
        &self,
        request: &VendorLaunchRequest,
    ) -> Result<VendorLaunchPlan, VendorAdapterError> {
        // Place `--remote-control` before `--permission-mode <mode>` so `--remote-control [name]`
        // in Commander.js is always followed by a `--` flag and never consumes a trailing
        // positional `<prompt>` when `model` and `thinking_effort` are both `None`.
        let permission_args = crate::host_permission_args(
            fl_core::permissions::Vendor::Claude,
            self.vendor_id(),
            request.permission_args.as_deref(),
            request.posture,
            request.auto_approval,
        )?;
        let cfg =
            self.validate_config(request.model.as_deref(), request.thinking_effort.as_deref())?;
        let binary = self.resolve_binary(request.home_dir.as_deref());
        let mut argv = vec![binary.clone()];
        if request.remote_control {
            argv.push("--remote-control".to_string());
        }
        argv.extend(permission_args.iter().cloned());

        if let Some(raw_sid) = request
            .binding
            .vendor_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let sid = validate_required_session_id(raw_sid, "prepare_launch")?;
            argv.extend(["--session-id".to_string(), sid.to_string()]);
            if let Some(display_name) = display_name_for_persona(&request.persona) {
                argv.extend(["--name".to_string(), display_name]);
            }
        }

        if let Some(model) = cfg.normalized_model {
            argv.extend(["--model".to_string(), model]);
        }
        if let Some(effort) = cfg.normalized_thinking_effort {
            argv.extend(["--effort".to_string(), effort]);
        }
        if !request.initial_prompt.trim().is_empty() {
            argv.push(safe_positional_prompt(&request.initial_prompt));
        }

        Ok(VendorLaunchPlan {
            vendor_id: self.vendor_id().to_string(),
            binary,
            argv,
            env: build_claude_launch_env(&request.persona, request.home_dir.as_deref()),
            cwd: request.cwd.clone(),
            remote_control: request.remote_control,
            permission_args,
        })
    }

    fn prepare_resume(
        &self,
        request: &AttachOrResumeRequest,
    ) -> Result<VendorLaunchPlan, VendorAdapterError> {
        let permission_args = crate::host_permission_args(
            fl_core::permissions::Vendor::Claude,
            self.vendor_id(),
            request.permission_args.as_deref(),
            request.posture,
            request.auto_approval,
        )?;
        let session_id =
            validate_required_session_id(&request.vendor_session_id, "prepare_resume")?;
        let cfg =
            self.validate_config(request.model.as_deref(), request.thinking_effort.as_deref())?;
        let binary = self.resolve_binary(request.home_dir.as_deref());
        let mut argv = vec![binary.clone()];
        if request.remote_control {
            argv.push("--remote-control".to_string());
        }
        argv.extend(permission_args.iter().cloned());
        argv.extend(["--resume".to_string(), session_id.to_string()]);

        if let Some(persona) = request.persona.as_deref()
            && let Some(display_name) = display_name_for_persona(persona)
        {
            argv.extend(["--name".to_string(), display_name]);
        }
        if let Some(model) = cfg.normalized_model {
            argv.extend(["--model".to_string(), model]);
        }
        if let Some(effort) = cfg.normalized_thinking_effort {
            argv.extend(["--effort".to_string(), effort]);
        }

        let persona = request.persona.as_deref().unwrap_or("");
        Ok(VendorLaunchPlan {
            vendor_id: self.vendor_id().to_string(),
            binary,
            argv,
            env: build_claude_launch_env(persona, request.home_dir.as_deref()),
            cwd: request.cwd.clone(),
            remote_control: request.remote_control,
            permission_args,
        })
    }
}

impl VendorHostAdapter for ClaudeHostAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_CLAUDE_BIN")
    }

    fn validate_config(
        &self,
        model: Option<&str>,
        thinking_effort: Option<&str>,
    ) -> Result<VendorConfigSpec, VendorAdapterError> {
        let normalized_model = match model.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => Some(normalize_plain_model(Some(raw)).ok_or_else(|| {
                VendorAdapterError::InvalidConfig {
                    vendor: "claude".into(),
                    reason: format!(
                        "model `{raw}` is not a valid plain Claude model ID \
                         (expected plain model ID with optional [1m] or [200k] window tag)"
                    ),
                }
            })?),
        };

        let normalized_thinking_effort =
            match thinking_effort.map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some(raw) => Some(plain_thinking_level(Some(raw)).ok_or_else(|| {
                    VendorAdapterError::InvalidConfig {
                        vendor: "claude".into(),
                        reason: format!("thinking_effort `{raw}` is not a valid plain token"),
                    }
                })?),
            };

        Ok(VendorConfigSpec {
            normalized_model,
            normalized_thinking_effort,
            model_scope: ConfigEffectiveScope::NextLaunch,
            thinking_effort_scope: ConfigEffectiveScope::NextLaunch,
        })
    }
}

impl Session for ClaudeHostAdapter {
    fn find_active_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        Self::find_active_session_transcript_path(self, home_dir, vendor_session_id)
    }

    fn repair_session_transcript_tail(
        &self,
        transcript_path: &Path,
    ) -> Result<usize, VendorAdapterError> {
        Self::repair_session_transcript_tail(self, transcript_path)
    }

    fn estimate_post_compaction_context(
        &self,
        transcript_path: &Path,
    ) -> Result<ClaudePostCompactionContext, VendorAdapterError> {
        Self::estimate_post_compaction_context(self, transcript_path)
    }

    fn archive(&self, target: &TeardownTarget) -> Result<TeardownOutcome, VendorAdapterError> {
        let raw_sid = target.vendor_session_id.as_deref().unwrap_or("");
        let session_id = validate_required_session_id(raw_sid, "archive")?;

        let Some(home) = target
            .home_dir
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return Ok(TeardownOutcome::AlreadyAbsent);
        };

        let projects_dir = home.join(".claude").join("projects");
        let archived_root = home.join(".claude").join("archived");
        let target_file = format!("{session_id}.jsonl");
        let mut archived_any = false;

        if let Ok(entries) = fs::read_dir(&projects_dir) {
            for entry in entries.flatten() {
                let proj_path = entry.path();
                if !proj_path.is_dir() {
                    continue;
                }
                let src = proj_path.join(&target_file);
                if !src.is_file() {
                    continue;
                }
                let slug = entry.file_name();
                let dst_dir = archived_root.join(slug);
                fs::create_dir_all(&dst_dir).map_err(|e| VendorAdapterError::Transport {
                    vendor: "claude".into(),
                    reason: format!(
                        "failed to create archive directory {}: {e}",
                        dst_dir.display()
                    ),
                })?;
                let dst = dst_dir.join(&target_file);
                fs::rename(&src, &dst).map_err(|e| VendorAdapterError::Transport {
                    vendor: "claude".into(),
                    reason: format!(
                        "failed to archive Claude transcript {} to {}: {e}",
                        src.display(),
                        dst.display()
                    ),
                })?;
                archived_any = true;
            }
        }

        if archived_any {
            Ok(TeardownOutcome::Completed)
        } else {
            Ok(TeardownOutcome::AlreadyAbsent)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fl_core::vendor_adapter::{
        AdapterIdentityBinding, classify_claude_turn_role, extract_claude_message_content,
    };

    use super::*;
    use tempfile::TempDir;

    fn sample_binding() -> AdapterIdentityBinding {
        AdapterIdentityBinding::new("claude:ferris", 7, "Ferris.claude", Some((5150, 12345)))
    }

    #[test]
    fn update_status_reports_the_first_unknown_reason() {
        assert_eq!(
            claude_update_status([
                Err("managed-settings.json failed validation"),
                Ok(None),
                Err("settings.json unreadable"),
            ]),
            VendorUpdateStatus::Unknown("managed-settings.json failed validation")
        );
        assert_eq!(
            claude_update_status([Ok(Some(false)), Err("unrecognised value")]),
            VendorUpdateStatus::Unknown("unrecognised value")
        );
    }

    #[test]
    fn update_status_disabling_control_outranks_an_earlier_unknown() {
        assert_eq!(
            claude_update_status([Err("unrecognised value"), Ok(Some(true))]),
            VendorUpdateStatus::Disabled
        );
        assert_eq!(
            claude_update_status([Ok(Some(false)), Ok(None)]),
            VendorUpdateStatus::Enabled
        );
    }

    #[test]
    fn prepare_launch_places_remote_control_before_permission_mode_and_binds_session_id() {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();

        // Case 1: model and thinking_effort are both None — `--permission-mode` must still
        // sit immediately after `--remote-control` so Commander.js `--remote-control [name]`
        // never consumes the positional prompt.
        let req_minimal = VendorLaunchRequest {
            binding: sample_binding(),
            persona: "ferris".into(),
            model: None,
            thinking_effort: None,
            initial_prompt: "Hydrate and check roster".into(),
            cwd: Some(tmp.path().to_path_buf()),
            home_dir: Some(tmp.path().to_path_buf()),
            remote_control: true,
            posture: fl_core::permissions::Posture::Auto,
            auto_approval: None,
            permission_args: None,
        };
        let plan_minimal = adapter.prepare_launch(&req_minimal).unwrap();
        assert_eq!(
            &plan_minimal.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "Hydrate and check roster"
            ]
        );
        assert!(
            plan_minimal
                .env
                .iter()
                .any(|(k, v)| k == "AGENT_PERSONA" && v == "ferris"),
            "Claude launch env must carry AGENT_PERSONA"
        );

        // Case 2: explicit vendor_session_id binding, [1m] window tag on model, effort, and
        // leading-dash prompt.
        let session_uuid = "550e8400-e29b-41d4-a716-446655440000";
        let req_bound = VendorLaunchRequest {
            binding: sample_binding().with_vendor_session_id(session_uuid),
            persona: "ferris".into(),
            model: Some("opus[1m]".into()),
            thinking_effort: Some("high".into()),
            initial_prompt: "-v check status".into(),
            cwd: Some(tmp.path().to_path_buf()),
            home_dir: Some(tmp.path().to_path_buf()),
            remote_control: true,
            posture: fl_core::permissions::Posture::Auto,
            auto_approval: None,
            permission_args: None,
        };
        let plan_bound = adapter.prepare_launch(&req_bound).unwrap();
        assert_eq!(
            &plan_bound.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--session-id",
                session_uuid,
                "--name",
                "Ferris",
                "--model",
                "opus[1m]",
                "--effort",
                "high",
                "Prompt: -v check status",
            ]
        );
        assert_eq!(plan_bound.cwd.as_deref(), Some(tmp.path()));
    }

    /// The caller's precompiled permission arguments take the place of the posture flags, once,
    /// and the plan reports them; without them the plan reports the posture compile.
    #[test]
    fn precompiled_permission_args_are_used_as_they_are() {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();
        let args: Vec<String> = [
            "--permission-mode",
            "acceptEdits",
            "--settings",
            r#"{"permissions":{"deny":["WebFetch"]}}"#,
        ]
        .map(String::from)
        .to_vec();
        let req = VendorLaunchRequest {
            binding: sample_binding(),
            persona: "ferris".into(),
            model: None,
            thinking_effort: None,
            initial_prompt: "Hydrate".into(),
            cwd: None,
            home_dir: Some(tmp.path().to_path_buf()),
            remote_control: true,
            // A posture that would add a bypass flag: the precompiled arguments win.
            posture: fl_core::permissions::Posture::Bypass,
            auto_approval: None,
            permission_args: Some(args.clone()),
        };
        let plan = adapter.prepare_launch(&req).unwrap();
        let mut expected = vec!["--remote-control".to_string()];
        expected.extend(args.iter().cloned());
        expected.push("Hydrate".into());
        assert_eq!(&plan.argv[1..], expected.as_slice());
        assert_eq!(plan.permission_args, args);

        let mut resume =
            AttachOrResumeRequest::new(sample_binding(), "550e8400-e29b-41d4-a716-446655440000");
        resume.posture = fl_core::permissions::Posture::Bypass;
        resume.permission_args = Some(args.clone());
        let plan = adapter.prepare_resume(&resume).unwrap();
        assert!(plan.argv.windows(args.len()).any(|w| w == args.as_slice()));
        assert!(!plan.argv.iter().any(|a| a == "bypassPermissions"));
        assert_eq!(plan.permission_args, args);

        let older = VendorLaunchRequest {
            permission_args: None,
            posture: fl_core::permissions::Posture::Auto,
            ..req
        };
        let plan = adapter.prepare_launch(&older).unwrap();
        assert_eq!(plan.permission_args, ["--permission-mode", "auto"]);
    }

    #[test]
    fn prepare_resume_requires_explicit_session_id_and_never_uses_continue() {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();

        let empty_req = AttachOrResumeRequest::new(sample_binding(), "   ");
        let err = adapter.prepare_resume(&empty_req).unwrap_err();
        assert!(
            matches!(err, VendorAdapterError::MissingSessionIdentity { .. }),
            "empty vendor_session_id must fail with MissingSessionIdentity, got: {err:?}"
        );

        let flag_injection_req = AttachOrResumeRequest::new(sample_binding(), "--continue");
        let err = adapter.prepare_resume(&flag_injection_req).unwrap_err();
        assert!(
            matches!(err, VendorAdapterError::InvalidConfig { .. }),
            "flag-like vendor_session_id must fail with InvalidConfig, got: {err:?}"
        );

        let uuid = "019d8f34-89cd-7e43-8a66-31f3b49788b7";
        let mut valid_req = AttachOrResumeRequest::new(sample_binding(), uuid);
        valid_req.persona = Some("kayla".into());
        valid_req.model = Some("claude-sonnet-4-5[200k]".into());
        valid_req.thinking_effort = Some("max".into());
        valid_req.cwd = Some(tmp.path().to_path_buf());
        valid_req.home_dir = Some(tmp.path().to_path_buf());

        let plan = adapter.prepare_resume(&valid_req).unwrap();
        assert_eq!(
            &plan.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--resume",
                uuid,
                "--name",
                "Kayla",
                "--model",
                "claude-sonnet-4-5[200k]",
                "--effort",
                "max",
            ]
        );
        assert!(
            !plan
                .argv
                .iter()
                .any(|arg| arg == "--continue" || arg == "-c")
        );
        assert_eq!(plan.cwd.as_deref(), Some(tmp.path()));
    }

    /// Role and content of each conversational record, as the post-compaction estimate counts
    /// them.
    fn conversational_turns(raw: &str) -> Vec<(String, String)> {
        raw.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|val| {
                let role = classify_claude_turn_role(&val)?;
                let content = extract_claude_message_content(&val);
                (!content.is_empty()).then_some((role, content))
            })
            .collect()
    }

    #[test]
    fn queued_prompts_count_in_order_and_notifications_are_excluded() {
        let adapter = ClaudeHostAdapter::new();
        let raw = [
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"first tool"}]}}"#,
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":"operator prompt"}}"#,
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"peer"},"prompt":"peer prompt"}}"#,
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"task-notification"},"prompt":"notification"}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"second tool"}]}}"#,
        ].join("\n");
        let turns = conversational_turns(&raw);
        let turns: Vec<_> = turns
            .iter()
            .map(|(role, content)| (role.as_str(), content.as_str()))
            .collect();
        assert_eq!(
            turns,
            [
                ("tool", "first tool"),
                ("user", "operator prompt"),
                ("user", "peer prompt"),
                ("tool", "second tool")
            ]
        );
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join(".claude/projects/test");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("session.jsonl");
        fs::write(&path, &raw).unwrap();
        let context = adapter.estimate_post_compaction_context(&path).unwrap();
        assert_eq!(context.turn_count, 4);
        let expected_bytes: usize = raw
            .lines()
            .enumerate()
            .filter(|(i, _)| *i != 3)
            .map(|(_, line)| line.len())
            .sum();
        assert_eq!(
            context.post_compact_conversational_bytes,
            expected_bytes as u64
        );
    }

    #[test]
    fn queued_prompt_arrays_extract_the_same_text_shapes_as_the_hub() {
        let adapter = ClaudeHostAdapter::new();
        let raw = [
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":["raw string",{"text":"untyped text"},{"content":"untyped content"},{"type":"text","text":"typed text"},{"type":"image","source":{"type":"base64","data":"ignored"}},{"type":"thinking","text":"hidden"},{"type":"tool_use","name":"ignored"},{"type":"tool_result","content":["nested string",{"content":"nested content"}]}]}}"#,
            r#"{"type":"attachment","isSidechain":true,"attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":["sidechain"]}}"#,
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"task-notification"},"prompt":["notification"]}}"#,
        ].join("\n");
        let turns = conversational_turns(&raw);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].0, "user");
        assert_eq!(
            turns[0].1,
            "raw string\nuntyped text\nuntyped content\ntyped text\nnested string\nnested content"
        );
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join(".claude/projects/test");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("session.jsonl");
        fs::write(&path, &raw).unwrap();
        let context = adapter.estimate_post_compaction_context(&path).unwrap();
        assert_eq!(context.turn_count, 1);
        assert_eq!(
            context.post_compact_conversational_bytes,
            raw.lines().next().unwrap().len() as u64
        );
    }

    #[test]
    fn archive_requires_explicit_session_id_and_preserves_sibling_transcripts() {
        let tmp = TempDir::new().unwrap();
        let proj_dir = tmp
            .path()
            .join(".claude")
            .join("projects")
            .join("ferroloop");
        fs::create_dir_all(&proj_dir).unwrap();

        let owned_uuid = "11111111-2222-3333-4444-555555555555";
        let sibling_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let owned_file = proj_dir.join(format!("{owned_uuid}.jsonl"));
        let sibling_file = proj_dir.join(format!("{sibling_uuid}.jsonl"));
        fs::write(&owned_file, r#"{"uuid":"1","type":"user","content":"hi"}"#).unwrap();
        fs::write(
            &sibling_file,
            r#"{"uuid":"2","type":"user","content":"sibling"}"#,
        )
        .unwrap();

        let adapter = ClaudeHostAdapter::new();

        // Missing session ID is rejected.
        let missing_target = TeardownTarget {
            binding: sample_binding(),
            vendor_session_id: None,
            control_endpoint: None,
            home_dir: Some(tmp.path().to_path_buf()),
        };
        assert!(matches!(
            adapter.archive(&missing_target),
            Err(VendorAdapterError::MissingSessionIdentity { .. })
        ));

        // Archive moves only the owned session transcript and leaves the sibling untouched.
        let owned_target = TeardownTarget {
            binding: sample_binding(),
            vendor_session_id: Some(owned_uuid.into()),
            control_endpoint: None,
            home_dir: Some(tmp.path().to_path_buf()),
        };
        assert_eq!(
            adapter.archive(&owned_target).unwrap(),
            TeardownOutcome::Completed
        );
        assert!(
            !owned_file.exists(),
            "owned transcript must be moved out of projects/"
        );
        assert!(
            sibling_file.exists(),
            "sibling transcript in shared project dir must stay intact"
        );

        // Find still locates the archived transcript by exact UUID.
        let located = adapter
            .find_session_transcript_path(tmp.path(), owned_uuid)
            .unwrap()
            .expect("archived transcript should be locatable by exact UUID");
        assert!(located.exists());
    }

    #[test]
    fn find_active_session_transcript_path_ignores_archived_and_validates_session_id() {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();

        assert!(matches!(
            adapter.find_active_session_transcript_path(tmp.path(), "   "),
            Err(VendorAdapterError::MissingSessionIdentity { .. })
        ));
        for bad in ["../escape", "nested/id", "--continue", "-bad"] {
            assert!(
                matches!(
                    adapter.find_active_session_transcript_path(tmp.path(), bad),
                    Err(VendorAdapterError::InvalidConfig { .. })
                ),
                "expected InvalidConfig for {bad:?}"
            );
        }

        let uuid = "4d9bd978-abdb-432c-9f25-e002b9b3ae61";
        assert_eq!(
            adapter
                .find_active_session_transcript_path(tmp.path(), uuid)
                .unwrap(),
            None
        );

        let archived_dir = tmp
            .path()
            .join(".claude")
            .join("archived")
            .join("ferroloop");
        fs::create_dir_all(&archived_dir).unwrap();
        let archived_file = archived_dir.join(format!("{uuid}.jsonl"));
        fs::write(
            &archived_file,
            r#"{"uuid":"1","type":"user","content":"archived"}"#,
        )
        .unwrap();

        // Present only in archived/: active lookup MUST return None while general lookup finds it.
        assert_eq!(
            adapter
                .find_active_session_transcript_path(tmp.path(), uuid)
                .unwrap(),
            None
        );
        assert_eq!(
            adapter
                .find_session_transcript_path(tmp.path(), uuid)
                .unwrap(),
            Some(archived_file)
        );

        // Present in projects/: deterministic sorted project directory selection.
        let proj_b = tmp.path().join(".claude").join("projects").join("z-proj");
        let proj_a = tmp.path().join(".claude").join("projects").join("a-proj");
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&proj_a).unwrap();
        let file_b = proj_b.join(format!("{uuid}.jsonl"));
        let file_a = proj_a.join(format!("{uuid}.jsonl"));
        fs::write(&file_b, r#"{"uuid":"b","type":"user","content":"b"}"#).unwrap();
        fs::write(&file_a, r#"{"uuid":"a","type":"user","content":"a"}"#).unwrap();

        assert_eq!(
            adapter
                .find_active_session_transcript_path(tmp.path(), uuid)
                .unwrap(),
            Some(file_a)
        );
    }

    #[test]
    fn repair_session_transcript_tail_preserves_complete_dangling_tool_use_and_sigkill_transcripts()
    {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();
        let proj_dir = tmp
            .path()
            .join(".claude")
            .join("projects")
            .join("ferroloop");
        fs::create_dir_all(&proj_dir).unwrap();

        // 1. Complete JSONL ending with a dangling tool_use + SIGKILL metadata (no Archive record).
        let dangling_path = proj_dir.join("dangling.jsonl");
        let complete_lines = concat!(
            r#"{"type":"bridge-session","sessionId":"4d9bd978-abdb-432c-9f25-e002b9b3ae61","bridgeSessionId":"cse_01SP4ortBQU3hQGNi4NtM8pN"}"#,
            "\n",
            r#"{"uuid":"u-1","type":"user","message":{"role":"user","content":"Run sleep"}}"#,
            "\n",
            r#"{"uuid":"a-1","type":"assistant","message":{"model":"claude-opus-5-5","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"toolu_01","name":"Bash","input":{"command":"sleep 25"}}]}}"#,
            "\n"
        );
        fs::write(&dangling_path, complete_lines).unwrap();
        assert_eq!(
            adapter
                .repair_session_transcript_tail(&dangling_path)
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&dangling_path).unwrap(), complete_lines.as_bytes());

        // 2. Complete JSONL without a trailing newline must also remain byte-for-byte untouched.
        let no_nl_path = proj_dir.join("no_nl.jsonl");
        let no_nl = complete_lines.trim_end_matches('\n');
        fs::write(&no_nl_path, no_nl).unwrap();
        assert_eq!(
            adapter.repair_session_transcript_tail(&no_nl_path).unwrap(),
            0
        );
        assert_eq!(fs::read(&no_nl_path).unwrap(), no_nl.as_bytes());

        // 3. Torn trailing non-JSON fragment (including torn UTF-8 bytes) is backed up to
        //    `<file>.fl-torn-tail-<ts>` (mode 0600) and truncated back to the last valid newline.
        let torn_path = proj_dir.join("torn.jsonl");
        let mut torn_bytes = complete_lines.as_bytes().to_vec();
        let fragment = b"{\"type\":\"assistant\",\"message\":{\"content\":\"\xe2\x97";
        torn_bytes.extend_from_slice(fragment);
        fs::write(&torn_path, &torn_bytes).unwrap();

        let removed = adapter.repair_session_transcript_tail(&torn_path).unwrap();
        assert_eq!(removed, fragment.len());
        assert_eq!(fs::read(&torn_path).unwrap(), complete_lines.as_bytes());

        let backups: Vec<PathBuf> = fs::read_dir(&proj_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("torn.jsonl.fl-torn-tail-"))
            })
            .collect();
        assert_eq!(backups.len(), 1, "expected 1 torn-tail backup file");
        assert_eq!(fs::read(&backups[0]).unwrap(), fragment);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "backup must be 0600, got {mode:o}");
        }

        // 4. Transcript with zero valid JSON lines returns Err and is NEVER truncated on disk.
        let all_bad_path = proj_dir.join("all_bad.jsonl");
        let bad_payload = b"{\"type\":\"user\",\"message\":";
        fs::write(&all_bad_path, bad_payload).unwrap();
        assert!(matches!(
            adapter.repair_session_transcript_tail(&all_bad_path),
            Err(VendorAdapterError::Transport { .. })
        ));
        assert_eq!(fs::read(&all_bad_path).unwrap(), bad_payload);
        assert!(matches!(
            adapter.estimate_post_compaction_context(&all_bad_path),
            Err(VendorAdapterError::Transport { .. })
        ));

        // 5. Path outside `.claude/projects` or symlinked transcript is refused.
        let outside_path = tmp.path().join("outside.jsonl");
        fs::write(&outside_path, complete_lines).unwrap();
        assert!(matches!(
            adapter.repair_session_transcript_tail(&outside_path),
            Err(VendorAdapterError::Transport { .. })
        ));
        assert!(matches!(
            adapter.estimate_post_compaction_context(&outside_path),
            Err(VendorAdapterError::Transport { .. })
        ));

        #[cfg(unix)]
        {
            let symlink_path = proj_dir.join("symlinked.jsonl");
            std::os::unix::fs::symlink(&outside_path, &symlink_path).unwrap();
            assert!(matches!(
                adapter.repair_session_transcript_tail(&symlink_path),
                Err(VendorAdapterError::Transport { .. })
            ));
            assert!(matches!(
                adapter.estimate_post_compaction_context(&symlink_path),
                Err(VendorAdapterError::Transport { .. })
            ));
        }
    }

    #[test]
    fn estimate_post_compaction_context_computes_tokens_bytes_model_and_bridge_session() {
        let tmp = TempDir::new().unwrap();
        let adapter = ClaudeHostAdapter::new();
        let proj_dir = tmp
            .path()
            .join(".claude")
            .join("projects")
            .join("ferroloop");
        fs::create_dir_all(&proj_dir).unwrap();

        // Case 1: Uncompacted SIGKILL transcript with bridge-session, telemetry bloat, sidechains,
        // and a trailing <synthetic> 0-token interrupted-turn recovery record.
        let uncompacted_path = proj_dir.join("uncompacted.jsonl");
        let user_line = r#"{"uuid":"u-1","type":"user","isSidechain":false,"message":{"role":"user","content":"Inspect workspace"}}"#;
        let asst_line = r#"{"uuid":"a-1","type":"assistant","isSidechain":false,"message":{"model":"claude-opus-5-5","role":"assistant","usage":{"input_tokens":2,"cache_creation_input_tokens":974,"cache_read_input_tokens":387420,"output_tokens":612},"content":[{"type":"text","text":"Workspace clean."}]}}"#;
        let synth_tool = r#"{"uuid":"u-2","type":"user","isSidechain":false,"toolDenialKind":"interrupted","message":{"role":"user","content":[{"type":"tool_result","is_error":true,"tool_use_id":"toolu_01","content":"[Tool call interrupted]"}]}}"#;
        let synth_asst = r#"{"uuid":"a-2","type":"assistant","isSidechain":false,"message":{"model":"<synthetic>","role":"assistant","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"No response requested."}]}}"#;
        let uncompacted = [
            r#"{"type":"bridge-session","sessionId":"4d9bd978-abdb-432c-9f25-e002b9b3ae61","bridgeSessionId":"cse_01SP4ortBQU3hQGNi4NtM8pN"}"#,
            r#"{"type":"attachment","blob":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}"#,
            r#"{"type":"api-request-shape","payload":"BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"}"#,
            r#"{"type":"api-request","payload":"CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"}"#,
            r#"{"type":"queue-operation","timestamp":"2026-11-09T20:00:00Z"}"#,
            r#"{"type":"cost-state","costUSD":1.25}"#,
            r#"{"type":"file-history-snapshot","files":[]}"#,
            user_line,
            asst_line,
            r#"{"uuid":"sc-1","type":"assistant","isSidechain":true,"message":{"model":"claude-haiku-4-5","role":"assistant","usage":{"input_tokens":999999,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"sidechain"}]}}"#,
            synth_tool,
            synth_asst,
        ]
        .join("\n");
        fs::write(&uncompacted_path, &uncompacted).unwrap();

        let ctx = adapter
            .estimate_post_compaction_context(&uncompacted_path)
            .unwrap();
        assert_eq!(ctx.turn_count, 4);
        assert_eq!(ctx.latest_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(ctx.active_context_tokens, Some(388_396));
        assert_eq!(
            ctx.post_compact_conversational_bytes,
            (user_line.len() + asst_line.len() + synth_tool.len() + synth_asst.len()) as u64
        );
        assert_eq!(
            ctx.bridge_session_id.as_deref(),
            Some("cse_01SP4ortBQU3hQGNi4NtM8pN")
        );
        assert!(ctx.has_persisted_bridge_session());

        // Case 2: Compacted transcript right after compact_boundary falls back to postTokens and
        // drops pre-compaction bytes/tokens while keeping bridge_session_id and latest_model.
        let compacted_path = proj_dir.join("compacted.jsonl");
        let compact_summary = r#"{"uuid":"cs-1","type":"user","isCompactSummary":true,"message":{"role":"user","content":"Compacted summary"}}"#;
        let compacted = [
            r#"{"type":"bridge-session","sessionId":"032bc4ff-1451-486f-95ec-69215c9773bc","bridgeSessionId":"cse_compacted_01"}"#,
            r#"{"uuid":"pre-u","type":"user","message":{"role":"user","content":"Huge pre-compact prompt"}}"#,
            r#"{"uuid":"pre-a","type":"assistant","message":{"model":"claude-sonnet-5-5","role":"assistant","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":850000},"content":[{"type":"text","text":"Pre-compact reply"}]}}"#,
            r#"{"type":"system","subtype":"compact_boundary","compactMetadata":{"trigger":"auto","preTokens":851010,"postTokens":21769,"cumulativeDroppedTokens":2818270}}"#,
            compact_summary,
        ]
        .join("\n");
        fs::write(&compacted_path, &compacted).unwrap();

        let ctx_post_boundary = adapter
            .estimate_post_compaction_context(&compacted_path)
            .unwrap();
        assert_eq!(ctx_post_boundary.turn_count, 3);
        assert_eq!(
            ctx_post_boundary.latest_model.as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(ctx_post_boundary.active_context_tokens, Some(21_769));
        assert_eq!(
            ctx_post_boundary.post_compact_conversational_bytes,
            compact_summary.len() as u64
        );
        assert_eq!(
            ctx_post_boundary.bridge_session_id.as_deref(),
            Some("cse_compacted_01")
        );

        // Case 3: Real assistant turn after compact_boundary supersedes postTokens.
        let post_asst = r#"{"uuid":"post-a","type":"assistant","message":{"model":"claude-sonnet-5-5","role":"assistant","usage":{"input_tokens":2,"cache_creation_input_tokens":2085,"cache_read_input_tokens":893089},"content":[{"type":"text","text":"Post-compact reply"}]}}"#;
        let compacted_grown = format!("{compacted}\n{post_asst}\n");
        fs::write(&compacted_path, &compacted_grown).unwrap();

        let ctx_grown = adapter
            .estimate_post_compaction_context(&compacted_path)
            .unwrap();
        assert_eq!(ctx_grown.turn_count, 4);
        assert_eq!(ctx_grown.active_context_tokens, Some(895_176));
        assert_eq!(
            ctx_grown.post_compact_conversational_bytes,
            (compact_summary.len() + post_asst.len()) as u64
        );

        // Case 4: Torn trailing line is ignored by estimate without modifying the file, whereas
        // a corrupt non-trailing line returns Err.
        let torn_view_path = proj_dir.join("torn_view.jsonl");
        let with_torn_tail = format!("{compacted_grown}{{\"torn\":");
        fs::write(&torn_view_path, &with_torn_tail).unwrap();
        let ctx_torn = adapter
            .estimate_post_compaction_context(&torn_view_path)
            .unwrap();
        assert_eq!(ctx_torn, ctx_grown);
        assert_eq!(
            fs::read_to_string(&torn_view_path).unwrap(),
            with_torn_tail,
            "estimate_post_compaction_context must not modify transcript on disk"
        );

        let mid_corrupt_path = proj_dir.join("mid_corrupt.jsonl");
        let mid_corrupt = format!("{compacted}\n{{\"corrupt_mid\":\n{post_asst}\n");
        fs::write(&mid_corrupt_path, &mid_corrupt).unwrap();
        assert!(matches!(
            adapter.estimate_post_compaction_context(&mid_corrupt_path),
            Err(VendorAdapterError::Transport { .. })
        ));
    }

    #[test]
    fn vendor_host_adapter_trait_object_exposes_transcript_preflight_repair_and_estimation() {
        let tmp = TempDir::new().unwrap();
        let registry = crate::default_vendor_host_adapter_registry();
        let adapter: Arc<dyn VendorHostAdapter> =
            registry.lookup("claude").expect("claude host adapter");

        let uuid = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";
        let proj_dir = tmp
            .path()
            .join(".claude")
            .join("projects")
            .join("ferroloop");
        fs::create_dir_all(&proj_dir).unwrap();
        let tx_path = proj_dir.join(format!("{uuid}.jsonl"));
        let valid_line = r#"{"uuid":"a-1","type":"assistant","message":{"model":"claude-sonnet-4@20250514","role":"assistant","usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":1000},"content":[{"type":"text","text":"Ready"}]}}"#;
        fs::write(&tx_path, format!("{valid_line}\n{{\"torn\":")).unwrap();

        let located = adapter
            .find_active_session_transcript_path(tmp.path(), uuid)
            .unwrap()
            .expect("active transcript path via VendorHostAdapter");
        assert_eq!(located, tx_path);

        let removed = adapter.repair_session_transcript_tail(&located).unwrap();
        assert_eq!(removed, b"{\"torn\":".len());

        let ctx = adapter.estimate_post_compaction_context(&located).unwrap();
        assert_eq!(ctx.turn_count, 1);
        assert_eq!(
            ctx.latest_model.as_deref(),
            Some("claude-sonnet-4@20250514")
        );
        assert_eq!(ctx.active_context_tokens, Some(1010));
    }
}
