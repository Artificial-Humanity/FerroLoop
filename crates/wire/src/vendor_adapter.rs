//! Unified 7-vendor CLI adapter/wrapper interface and `fl-host` session mapping.
//!
//! Covers all interactive CLI vendors hosted under `fl-host`:
//! `claude`, `codex`, `antigravity`, `grok`, `muse`, `lemonade`, and `ollama`.

pub use crate::host_runtime::HostRuntimePort;
pub use fl_core::vendor_adapter::{
    PostCompactionContext, estimate_claude_post_compaction_context,
    find_claude_active_session_transcript_path, repair_claude_session_transcript_tail,
    validate_claude_transcript_path,
};

// The launch and screen data types live in `ferrohost-contracts`. These re-exports keep the old
// paths.
pub use ferrohost_contracts::argv::{
    is_plain_model_id, positional_prompt_argument as muse_prompt_argument,
};
pub use ferrohost_contracts::{LaunchSpec, StartupPromptRule, VendorLaunchOptions};
pub use ferrohost_grok_terminal::GROK_DIRECTORY_TRUST_PROMPT;
// The contracts the CLI tier implements. Re-exported so FerroLoop callers can name them here.
pub use ferrohost_contracts::{Adapter, Launch, Screen, Session, TerminalLaunch};

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ferrohost_grok_terminal::GrokTerminalAdapter;
use fl_core::VendorAdapterError;
use fl_core::permissions::{
    AutoApproval, Effect, EvidenceClass, LaunchPermission, Origin, Posture, ReceiptClass,
    ReceiptLine, ReceiptSubject, SandboxChoice, Transport, Vendor, VendorFacts, compile_launch,
};
use fl_host_proto::{ChildState, SessionId, SessionSummary};
use serde::{Deserialize, Serialize};

/// One permission receipt line returned by spin-up and remodel (`permission_receipts`).
///
/// Includes `summary` alongside `class` and `evidence` to satisfy the FerroDeck UI contract
/// (`{ class, summary, evidence? }`) as well as the underlying [`ReceiptLine`] fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionReceipt {
    pub subject: ReceiptSubject,
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<Effect>,
    pub requested: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native: Vec<String>,
    pub class: ReceiptClass,
    pub evidence: EvidenceClass,
    pub note: String,
    pub summary: String,
}

impl From<ReceiptLine> for PermissionReceipt {
    fn from(line: ReceiptLine) -> Self {
        let summary = if line.native.is_empty() {
            format!("{}: {}", line.requested, line.note)
        } else {
            format!(
                "{}: {} ({})",
                line.requested,
                line.native.join(" "),
                line.note
            )
        };
        Self {
            subject: line.subject,
            origin: line.origin,
            effect: line.effect,
            requested: line.requested,
            native: line.native,
            class: line.class,
            evidence: line.evidence,
            note: line.note,
            summary,
        }
    }
}

/// Permission launch arguments and receipts compiled for a vendor and posture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchPermissions {
    pub args: Vec<String>,
    pub receipts: Vec<PermissionReceipt>,
}

/// Compile the launch permission arguments and receipts for `vendor` and `posture` using the
/// vendor's default [`AutoApproval`] choice.
///
/// The five permission-compiler vendors (`claude`, `codex`, `muse`, `grok`, `antigravity`) run
/// `compile_posture` (as [`compile_launch`] of [`LaunchPermission::axes`]). Vendors without a permission compiler (`lemonade`, `ollama`, and custom
/// prompt-delivery or API vendors) accept only [`Posture::Auto`] with an `unsupported` receipt and
/// refuse any other posture with an actionable error.
pub fn launch_permissions(vendor: &str, posture: Posture) -> Result<LaunchPermissions, String> {
    launch_permissions_with_auto_approval(vendor, posture, None)
}

/// Compile the launch permission arguments and receipts for `vendor`, `posture`, and an optional
/// explicit [`AutoApproval`] choice (defaulting to [`Vendor::default_auto_approval`] when `None`).
/// The same as [`compile_launch_permission`] of [`LaunchPermission::axes`]`(posture)`. The
/// posture axes write no native file, so the launch form (`remote_control`) changes nothing here.
pub fn launch_permissions_with_auto_approval(
    vendor: &str,
    posture: Posture,
    auto_approval: Option<AutoApproval>,
) -> Result<LaunchPermissions, String> {
    compile_launch_permission(
        vendor,
        &LaunchPermission::axes(posture),
        auto_approval,
        false,
    )
}

/// The facts a launch of `vendor` compiles with: a PTY transport, and for Codex whether the
/// launch is a `codex --remote unix://` client of the shared app-server
/// ([`VendorFacts::remote_app_server`]). Both Codex launch tiers add `--remote unix://` exactly
/// when [`VendorLaunchOptions::remote_control`] is set ([`CodexCliAdapter`]'s
/// `remote_control_args`, and the host adapter's `prepare_launch`), so `remote_control` is that
/// option. For any other vendor it is ignored: their remote control is not a shared server.
pub fn launch_facts(vendor: Vendor, remote_control: bool) -> VendorFacts {
    VendorFacts::new(Transport::Pty)
        .with_remote_app_server(vendor == Vendor::Codex && remote_control)
}

/// Compile a launch permission for `vendor` into its per-session launch arguments and receipts
/// ([`compile_launch`] with [`launch_facts`]). `auto_approval` fills in the permission's
/// auto-approval choice when it has none (the Hub passes its setting for the vendor), and the
/// vendor's default applies when both are `None`. `remote_control` is the launch's
/// [`VendorLaunchOptions::remote_control`]: a Codex launch with it is a `--remote` client of the
/// shared app-server, which refuses a launch that needs explicit writable roots (#697).
///
/// A vendor without a permission compiler (`lemonade`, `ollama`, custom vendors) takes only
/// [`LaunchPermission::axes`] of [`Posture::Auto`], with no arguments and an `unsupported`
/// receipt; any other posture, a sandbox choice or a policy is refused, so nothing is dropped.
/// An `Err` is the refusal text.
pub fn compile_launch_permission(
    vendor: &str,
    permission: &LaunchPermission,
    auto_approval: Option<AutoApproval>,
    remote_control: bool,
) -> Result<LaunchPermissions, String> {
    let v = vendor.trim().to_ascii_lowercase();
    if let Ok(cv) = v.parse::<Vendor>() {
        let permission = permission.clone().or_auto_approval(auto_approval);
        let launch = compile_launch(cv, &launch_facts(cv, remote_control), &permission)
            .map_err(|e| e.to_string())?;
        return Ok(LaunchPermissions {
            args: launch.plan.launch_args,
            receipts: launch
                .plan
                .receipts
                .into_iter()
                .map(PermissionReceipt::from)
                .collect(),
        });
    }
    let LaunchPermission::Axes {
        posture,
        sandbox: SandboxChoice::VendorDefault,
        ..
    } = *permission
    else {
        return Err(format!(
            "vendor `{v}` has no permission compiler, so it cannot launch with a permission \
             preset, policy or sandbox choice; launch it without one"
        ));
    };
    if posture != Posture::Auto {
        return Err(format!(
            "vendor `{v}` cannot express posture `{posture}`: no permission flags exist for it"
        ));
    }
    Ok(LaunchPermissions {
        args: Vec::new(),
        receipts: vec![PermissionReceipt::from(ReceiptLine {
            subject: ReceiptSubject::Posture,
            origin: Origin::Axis,
            effect: None,
            requested: "posture Auto".to_string(),
            native: Vec::new(),
            class: ReceiptClass::Unsupported,
            evidence: EvidenceClass::Unsupported,
            note: format!(
                "vendor `{v}` has no permission compiler; auto preserves its native launch without permission flags"
            ),
        })],
    })
}

/// The CLI launch tier: an interactive vendor CLI hosted in `fl-host` that implements the
/// [`Launch`], [`Session`] and [`Screen`] contracts from `ferrohost-contracts`, plus the methods
/// whose types or callers stay in FerroLoop.
///
/// The CLI launch spec builders stay here rather than in [`Launch`]: they return a `String` error
/// that the Hub reports under the `posture` field, unlike the host tier's
/// [`Launch::prepare_launch`] errors, and their permission flags come from the FerroLoop
/// permission compiler (#635).
pub trait VendorCliAdapter: Launch + Session + Screen {
    /// Extract a native identity for source-backed registration. Unsupported by default.
    fn registration_native_id<'a>(
        &self,
        _route: &'a crate::identity::VendorRoute,
    ) -> Option<&'a str> {
        None
    }

    /// Validate vendor-specific route and hosted identity shape. This predicate alone
    /// never grants authority; the private source loader also checks uniqueness and liveness.
    fn validate_registration(
        &self,
        _entry: &crate::identity::RouteEntry,
        _persona: &str,
        _native_id: &str,
    ) -> bool {
        false
    }

    /// Optional environment variable overriding the binary path (`FL_WIRE_*_BIN`).
    fn binary_env_var(&self) -> Option<&str>;

    /// Resolve the executable path using `self.binary_env_var()`, `<home>/.local/bin`, or `$PATH`.
    fn resolve_binary(&self, home: Option<&Path>) -> String {
        let configured = self.binary_env_var().and_then(std::env::var_os);
        resolve_vendor_bin(configured, home, self.default_binary())
    }

    /// Normalize a requested model id for this vendor's CLI flags, or `None` when no `--model`
    /// argument should be passed.
    fn normalize_model(&self, requested: Option<&str>) -> Option<String>;

    /// Whether this vendor CLI supports starting sessions under remote control.
    fn supports_remote_control(&self) -> bool {
        false
    }

    /// CLI arguments that enable remote control for this session when [`VendorLaunchOptions::remote_control`]
    /// is `true`. Handled strictly at the adapter layer.
    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        Vec::new()
    }

    /// Build the full `LaunchSpec` (`env` + `argv`) with explicit [`VendorLaunchOptions`].
    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String>;

    /// Build the full `LaunchSpec` (`env` + `argv`) with an optional explicit `vendor_session_id`
    /// and [`VendorLaunchOptions`].
    #[allow(clippy::too_many_arguments)]
    fn build_launch_spec_with_session_options(
        &self,
        persona: &str,
        vendor_session_id: Option<&str>,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let _ = vendor_session_id;
        self.build_launch_spec_with_options(persona, model, thinking_level, prompt, home, options)
    }

    /// Build the `LaunchSpec` (`env` + `argv`) for resuming an existing vendor session
    /// identified by `vendor_session_id` with explicit [`VendorLaunchOptions`].
    fn build_resume_spec_with_options(
        &self,
        persona: &str,
        vendor_session_id: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let _ = (
            persona,
            vendor_session_id,
            model,
            thinking_level,
            home,
            options,
        );
        Err(format!(
            "vendor `{}` does not support CLI resume launch specs",
            self.vendor_id()
        ))
    }

    /// The permission arguments of a launch with `options`: the caller's precompiled
    /// [`VendorLaunchOptions::permission_args`] as they are, else the flags of
    /// [`Self::check_posture_with_auto_approval`]. Every launch spec builder puts exactly these
    /// where its permission flags go, so a caller that compiled a full launch permission
    /// ([`compile_launch_permission`]) is the one source of the argv's permission flags.
    fn launch_permission_args(&self, options: &VendorLaunchOptions) -> Result<Vec<String>, String> {
        match &options.permission_args {
            Some(args) => Ok(args.clone()),
            None => Ok(self
                .check_posture_with_auto_approval(options.posture, options.auto_approval)?
                .args),
        }
    }

    /// Whether a launch on this vendor can express `posture` with `auto_approval`, returning the
    /// compiled CLI flags and receipts when supported.
    fn check_posture_with_auto_approval(
        &self,
        posture: Posture,
        auto_approval: Option<AutoApproval>,
    ) -> Result<LaunchPermissions, String> {
        launch_permissions_with_auto_approval(self.vendor_id(), posture, auto_approval)
    }
}

/// The Muse model used when none is requested (or the request is unusable).
pub const MUSE_DEFAULT_MODEL: &str = "muse-wonder-full-1.0";

/// The Muse catalog model ids the CLI accepts for `--model`, default first.
pub const MUSE_CATALOG_MODELS: [&str; 3] =
    [MUSE_DEFAULT_MODEL, "muse-wonder-1.0", "muse-spark-1.3"];

/// The Muse reasoning effort tiers the CLI accepts for `--reasoning-effort`.
pub const MUSE_REASONING_EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Canonical lowercase Muse `--reasoning-effort` tier for `level`, or `None` when unsupported.
pub fn normalize_muse_reasoning_effort(level: Option<&str>) -> Option<&'static str> {
    let lower = level?.trim().to_ascii_lowercase();
    MUSE_REASONING_EFFORTS
        .iter()
        .copied()
        .find(|tier| *tier == lower)
}

/// Unversioned names the CLI rejects ("model ... does not exist"), with the catalog id each means.
const MUSE_MODEL_ALIASES: [(&str, &str); 3] = [
    ("muse-wonder-full", MUSE_DEFAULT_MODEL),
    ("muse-wonder", "muse-wonder-1.0"),
    ("muse-spark", "muse-spark-1.3"),
];

/// Default model used when launching `lemonade chat` without an explicit model.
pub const LEMONADE_DEFAULT_CLI_MODEL: &str = "Gemma-4-26B-A4B-it-GGUF";

/// The settings `LemonadeCliAdapter` reads for `lemonade --host`, in order; a blank one is
/// skipped. The `local` catalog in `fl-vendor-adapters` keeps a copy (checked in `fl-cli`).
pub const LEMONADE_HOST_VARS: [&str; 2] = ["FL_LEMONADE_HOST", "LEMONADE_HOST"];

/// The settings `LemonadeCliAdapter` reads for `lemonade --port`, in order; a blank one is
/// skipped.
pub const LEMONADE_PORT_VARS: [&str; 2] = ["FL_LEMONADE_PORT", "LEMONADE_PORT"];

/// The `lemonade --host` value when no host setting is set.
pub const LEMONADE_DEFAULT_HOST: &str = "127.0.0.1";

/// The `lemonade --port` value when no port setting is set.
pub const LEMONADE_DEFAULT_PORT: u16 = 13305;

/// Default model used when launching `ollama run` without an explicit model.
pub const OLLAMA_DEFAULT_CLI_MODEL: &str = "llama3.2";

/// The text Antigravity CLI prints when launching in an untrusted workspace directory.
pub const AGY_PROJECT_TRUST_PROMPT: &str = "Do you trust the contents of this project?";

/// The modal Claude Code prints on first launch when auto mode asks for environment setup.
pub const CLAUDE_AUTO_MODE_PROMPT: &str = "Teach auto mode about your environment";

// The Claude rule is dead data: `apply_startup_prompt_rules` in fl-hub handles Claude
// before it reads `Screen::startup_prompt_rules`. Phase 4 of the FerroHost migration
// (#635) removes the duplicate.
static CLAUDE_STARTUP_RULES: [StartupPromptRule; 1] = [StartupPromptRule {
    match_text: CLAUDE_AUTO_MODE_PROMPT,
    response_keys: "Escape",
    warn_on_miss: false,
}];

static AGY_STARTUP_RULES: [StartupPromptRule; 1] = [StartupPromptRule {
    match_text: AGY_PROJECT_TRUST_PROMPT,
    response_keys: "Enter",
    warn_on_miss: false,
}];

/// The model id to hand to `muse --model` for a requested `model`.
pub fn normalize_muse_model(requested: Option<&str>) -> String {
    let trimmed = requested.map_or("", str::trim);
    let lower = trimmed.to_ascii_lowercase();
    if let Some(id) = MUSE_CATALOG_MODELS.iter().find(|id| **id == lower) {
        return (*id).to_string();
    }
    if let Some((_, id)) = MUSE_MODEL_ALIASES.iter().find(|(alias, _)| *alias == lower) {
        return (*id).to_string();
    }
    let plain = trimmed.len() <= 64
        && trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if plain {
        trimmed.to_string()
    } else {
        MUSE_DEFAULT_MODEL.to_string()
    }
}

/// Split a trailing context-window tag (`[1m]`, `[200k]`: one to four digits, then lower-case
/// `k` or `m`) off a model id. `None` for an id with no such tag.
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

/// A plain model id cannot be interpreted as a command-line option. It may end in ONE
/// context-window tag (`opus[1m]`, `sonnet[1m]`: [`split_window_tag`]); no other bracket is
/// accepted.
pub fn normalize_plain_model(requested: Option<&str>) -> Option<String> {
    let id = requested?.trim();
    let base = split_window_tag(id).map_or(id, |(base, _)| base);
    is_plain_model_id(base).then(|| id.to_string())
}

/// Split a trailing `-low`, `-medium` or `-high` off a model id. An id with no such suffix
/// is returned whole with no thinking level.
pub fn split_agy_thinking_suffix(model_id: &str) -> (String, Option<String>) {
    for level in ["low", "medium", "high"] {
        if let Some(base) = model_id.strip_suffix(&format!("-{level}"))
            && !base.is_empty()
        {
            return (base.to_string(), Some(level.to_string()));
        }
    }
    (model_id.to_string(), None)
}

/// The `agy --model` id for `model`.
pub fn agy_cli_model_id(model: &str, thinking_level: Option<&str>) -> String {
    let model = model.trim().to_ascii_lowercase();
    if model.is_empty() {
        return String::new();
    }
    let (base, existing) = split_agy_thinking_suffix(&model);
    let base = match base.as_str() {
        "argon" | "argon-4" | "argon-4.0" | "gemini-4.0-argon" => "gemini-4-argon",
        other => other,
    };
    if base == "gpt-oss-120b" {
        return format!("{base}-medium");
    }
    let explicit = thinking_level
        .map(|level| level.trim().to_ascii_lowercase())
        .filter(|level| matches!(level.as_str(), "low" | "medium" | "high"));
    let effort = explicit
        .or(existing)
        .unwrap_or_else(|| "medium".to_string());
    format!("{base}-{effort}")
}

/// `level` trimmed, when it is a plain token ([`is_plain_model_id`]) that is safe as one argv
/// element or one config value. Empty and non-plain values (quotes, spaces, `;`, newlines) are
/// dropped, never escaped.
pub fn plain_thinking_level(level: Option<&str>) -> Option<&str> {
    level.map(str::trim).filter(|l| is_plain_model_id(l))
}

/// `AGENT_PERSONA` (omitted for `codex`, which shares one `codex app-server` daemon across
/// sessions), `MUSE_NO_AUTO_UPDATE=1` for `muse` (so the `~/.local/bin/muse` launcher never forks
/// a background auto-update subshell that pins the session supervisor), plus a `PATH` that starts
/// with `<home>/.local/bin` when that directory is not already a `PATH` entry.
pub fn launch_env_for_vendor(
    vendor: &str,
    persona: &str,
    home: Option<&Path>,
) -> Vec<(String, String)> {
    launch_env_for_vendor_with_generation(vendor, persona, home, None)
}

/// Same as [`launch_env_for_vendor`], plus `AGENT_HYDRATION_GENERATION=<G>` for per-session CLI
/// vendors (omitted for `codex`, which shares one `codex app-server` daemon across sessions).
pub fn launch_env_for_vendor_with_generation(
    vendor: &str,
    persona: &str,
    home: Option<&Path>,
    hydration_generation: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if vendor != "codex" {
        env.push(("AGENT_PERSONA".into(), persona.into()));
    }
    if vendor == "muse" {
        env.push(("MUSE_NO_AUTO_UPDATE".into(), "1".into()));
    }
    if let Some(path) = path_with_local_bin(home) {
        env.push(("PATH".into(), path));
    }
    if vendor != "codex"
        && let Some(generation) = hydration_generation
            .map(str::trim)
            .filter(|g| !g.is_empty())
    {
        env.push(("AGENT_HYDRATION_GENERATION".into(), generation.into()));
    }
    env
}

fn path_with_local_bin(home: Option<&Path>) -> Option<String> {
    let local = home?.join(".local").join("bin");
    let current = std::env::var("PATH").unwrap_or_default();
    Some(with_local_bin(&local, &current))
}

/// `path` unchanged when `local` is already a component; otherwise `local` first.
pub fn with_local_bin(local: &Path, path: &str) -> String {
    if std::env::split_paths(path).any(|entry| entry == local) {
        return path.to_string();
    }
    let local = local.to_string_lossy();
    if path.is_empty() {
        local.into_owned()
    } else {
        format!("{local}:{path}")
    }
}

/// Resolve a configured binary, then a user-local binary, then a PATH command.
pub fn resolve_vendor_bin(
    configured: Option<OsString>,
    home: Option<&Path>,
    bin_name: &str,
) -> String {
    if let Some(bin) = configured.filter(|b| !b.is_empty()) {
        return bin.to_string_lossy().into_owned();
    }
    home.map(|h| h.join(".local").join("bin").join(bin_name))
        .filter(|p| p.is_file())
        .map_or_else(
            || bin_name.to_string(),
            |p| p.to_string_lossy().into_owned(),
        )
}

// ---------------------------------------------------------------------------
// 7 Built-in Vendor CLI Adapters
// ---------------------------------------------------------------------------

fn claude_display_name_for_persona(persona: &str) -> Option<String> {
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

fn normalize_claude_resume_effort(level: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = level.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > 32 || !is_plain_model_id(raw) {
        return Err(format!(
            "thinking_effort `{raw}` is not a valid plain token"
        ));
    }
    let lower = raw.to_ascii_lowercase();
    if ["low", "medium", "high", "xhigh", "max"].contains(&lower.as_str()) {
        Ok(Some(lower))
    } else {
        Ok(Some(raw.to_string()))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeCliAdapter;

// Only this module can construct the authority policy. Dynamic or caller-provided
// adapters may describe policy but cannot mint a source-backed binding.
pub(crate) struct HostedPastePolicy(ClaudeCliAdapter);
impl HostedPastePolicy {
    pub(crate) fn adapter(&self) -> &dyn VendorCliAdapter {
        &self.0
    }
}

/// Source-derived hosted terminal registration. Fields and acquisition policy are private.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClaudeRegistrationBinding(crate::registration_evidence::RegistrationBinding);

pub use crate::registration_evidence::RegistrationError as ClaudeRegistrationError;

impl ClaudeRegistrationBinding {
    pub fn validate_source(source: &Path) -> Result<(), ClaudeRegistrationError> {
        crate::registration_evidence::RegistrationBinding::validate_source(source)
    }
    pub fn from_intent(
        source: PathBuf,
        intent: &str,
    ) -> Result<Option<Self>, ClaudeRegistrationError> {
        crate::registration_evidence::RegistrationBinding::from_intent(
            source,
            intent,
            &HostedPastePolicy(ClaudeCliAdapter),
        )
        .map(|binding| binding.map(Self))
    }
    pub fn acquire(
        source: PathBuf,
        native_id: &str,
        persona: &str,
    ) -> Result<Self, ClaudeRegistrationError> {
        crate::registration_evidence::RegistrationBinding::acquire(
            source,
            native_id,
            persona,
            &HostedPastePolicy(ClaudeCliAdapter),
        )
        .map(Self)
    }
    pub(crate) fn revalidate(
        &self,
    ) -> Result<&crate::identity::RouteEntry, ClaudeRegistrationError> {
        self.0.revalidate(&HostedPastePolicy(ClaudeCliAdapter))
    }
    pub(crate) fn persona(&self) -> &str {
        self.0.persona()
    }
    pub fn persona_name(&self) -> &str {
        self.0.persona()
    }
    pub fn native_session(&self) -> &str {
        self.0.native_session()
    }
}

impl Adapter for ClaudeCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "claude"
    }
}

impl Launch for ClaudeCliAdapter {
    fn default_binary(&self) -> &str {
        "claude"
    }

    /// Any plain token is passed through (`--effort` / reasoning effort); it applies with or
    /// without `--model`.
    fn check_thinking_level(&self, _model: Option<&str>, _level: &str) -> Result<(), String> {
        Ok(())
    }
}

impl VendorCliAdapter for ClaudeCliAdapter {
    fn registration_native_id<'a>(
        &self,
        route: &'a crate::identity::VendorRoute,
    ) -> Option<&'a str> {
        match route {
            crate::identity::VendorRoute::Claude { session_id, .. } => Some(session_id.as_str()),
            _ => None,
        }
    }

    fn validate_registration(
        &self,
        entry: &crate::identity::RouteEntry,
        persona: &str,
        native_id: &str,
    ) -> bool {
        uuid::Uuid::parse_str(native_id).is_ok()
            && entry
                .hosted_id
                .as_deref()
                .and_then(|id| crate::identity::parse_hosted_identity(id).ok())
                .is_some_and(|(vendor, name)| vendor == self.vendor_id() && name == persona)
            && matches!(&entry.route, crate::identity::VendorRoute::Claude { session_id, .. } if session_id.trim() == native_id && !session_id.trim().is_empty())
    }

    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_CLAUDE_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        normalize_plain_model(requested)
    }

    fn supports_remote_control(&self) -> bool {
        true
    }

    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        vec!["--remote-control".to_string()]
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        self.build_launch_spec_with_session_options(
            persona,
            None,
            model,
            thinking_level,
            prompt,
            home,
            options,
        )
    }

    fn build_launch_spec_with_session_options(
        &self,
        persona: &str,
        vendor_session_id: Option<&str>,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        // Place `--remote-control` before `--permission-mode <mode>` so `--remote-control [name]`
        // (which accepts an optional name in Commander.js) is always followed by a `--` flag
        // and never consumes the trailing positional `<prompt>` when `model` and
        // `thinking_level` are both `None`.
        let perms = self.launch_permission_args(&options)?;
        let mut argv = vec![self.resolve_binary(home)];
        if options.remote_control {
            argv.extend(self.remote_control_args(persona));
        }
        argv.extend(perms);
        if let Some(raw_sid) = vendor_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let sid =
                fl_core::vendor_adapter::validate_claude_session_id(raw_sid, "prepare_launch")
                    .map_err(|e| e.to_string())?;
            argv.extend(["--session-id".to_string(), sid.to_string()]);
            if let Some(display_name) = claude_display_name_for_persona(persona) {
                argv.extend(["--name".to_string(), display_name]);
            }
        }
        if let Some(m) = self.normalize_model(model) {
            argv.extend(["--model".to_string(), m]);
        }
        if let Some(level) = plain_thinking_level(thinking_level) {
            argv.extend(["--effort".to_string(), level.to_string()]);
        }
        argv.push(muse_prompt_argument(prompt));
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }

    fn build_resume_spec_with_options(
        &self,
        persona: &str,
        vendor_session_id: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let session_id = fl_core::vendor_adapter::validate_claude_session_id(
            vendor_session_id,
            "prepare_resume",
        )
        .map_err(|e| e.to_string())?;
        let normalized_model = match model.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => Some(normalize_plain_model(Some(raw)).ok_or_else(|| {
                format!(
                    "model `{raw}` is not a valid plain Claude model ID \
                     (expected plain model ID with optional [1m] or [200k] window tag)"
                )
            })?),
        };
        let normalized_effort = normalize_claude_resume_effort(thinking_level)?;

        let mut argv = vec![self.resolve_binary(home)];
        if options.remote_control {
            argv.extend(self.remote_control_args(persona));
        }
        argv.extend(perms);
        argv.extend(["--resume".to_string(), session_id.to_string()]);
        if let Some(display_name) = claude_display_name_for_persona(persona) {
            argv.extend(["--name".to_string(), display_name]);
        }
        if let Some(m) = normalized_model {
            argv.extend(["--model".to_string(), m]);
        }
        if let Some(effort) = normalized_effort {
            argv.extend(["--effort".to_string(), effort]);
        }
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for ClaudeCliAdapter {
    fn find_active_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        find_claude_active_session_transcript_path(home_dir, vendor_session_id)
    }

    fn repair_session_transcript_tail(
        &self,
        transcript_path: &Path,
    ) -> Result<usize, VendorAdapterError> {
        repair_claude_session_transcript_tail(transcript_path)
    }

    fn estimate_post_compaction_context(
        &self,
        transcript_path: &Path,
    ) -> Result<PostCompactionContext, VendorAdapterError> {
        estimate_claude_post_compaction_context(transcript_path)
    }
}

impl Screen for ClaudeCliAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &CLAUDE_STARTUP_RULES
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CodexCliAdapter;

impl Adapter for CodexCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }
}

impl Launch for CodexCliAdapter {
    fn tool_processes_descend_from_cli(&self) -> bool {
        false
    }

    fn default_binary(&self) -> &str {
        "codex"
    }

    /// Any plain token is passed through (`--effort` / reasoning effort); it applies with or
    /// without `--model`.
    fn check_thinking_level(&self, _model: Option<&str>, _level: &str) -> Result<(), String> {
        Ok(())
    }
}

impl VendorCliAdapter for CodexCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_CODEX_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        normalize_plain_model(requested).filter(|m| split_window_tag(m).is_none())
    }

    fn supports_remote_control(&self) -> bool {
        true
    }

    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        vec!["--remote".to_string(), "unix://".to_string()]
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let mut argv = vec![self.resolve_binary(home)];
        argv.extend(perms);
        if options.remote_control {
            argv.extend(self.remote_control_args(persona));
        }
        if let Some(m) = self.normalize_model(model) {
            argv.extend(["--model".to_string(), m]);
        }
        if let Some(level) = plain_thinking_level(thinking_level) {
            argv.extend([
                "-c".to_string(),
                format!("model_reasoning_effort=\"{level}\""),
            ]);
        }
        argv.push(muse_prompt_argument(prompt));
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for CodexCliAdapter {}

impl Screen for CodexCliAdapter {}

/// Compatibility adapter for library callers using Wire without executable composition.
/// The shipped executable supplies the native FerroHost terminal adapter at startup.
#[derive(Debug, Clone, Copy, Default)]
pub struct AntigravityCliAdapter;

impl Adapter for AntigravityCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "antigravity"
    }
}

impl Launch for AntigravityCliAdapter {
    fn default_binary(&self) -> &str {
        "agy"
    }

    /// Antigravity takes its level only as the `-low|-medium|-high` suffix of the model id, so
    /// the level needs a model and must be one of those three; `gpt-oss-120b` only runs at medium.
    fn check_thinking_level(&self, model: Option<&str>, level: &str) -> Result<(), String> {
        let level = level.trim().to_ascii_lowercase();
        if !matches!(level.as_str(), "low" | "medium" | "high") {
            return Err(format!(
                "antigravity supports thinking_level low, medium or high, not `{level}`"
            ));
        }
        let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
            return Err(
                "antigravity applies thinking_level only through the model id: pass a model too"
                    .to_string(),
            );
        };
        let (base, _) = split_agy_thinking_suffix(&model.to_ascii_lowercase());
        if base == "gpt-oss-120b" && level != "medium" {
            return Err(format!(
                "model gpt-oss-120b only runs at thinking_level medium, not `{level}`"
            ));
        }
        Ok(())
    }
}

impl VendorCliAdapter for AntigravityCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_AGY_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        requested
            .map(|m| agy_cli_model_id(m, None))
            .and_then(|m| normalize_plain_model(Some(&m)))
            .filter(|m| split_window_tag(m).is_none())
    }

    fn supports_remote_control(&self) -> bool {
        true
    }

    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        vec!["--remote-control".to_string()]
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let mut argv = vec![self.resolve_binary(home)];
        argv.extend(perms);
        if options.remote_control {
            argv.extend(self.remote_control_args(persona));
        }
        let cli_model = model
            .map(|m| agy_cli_model_id(m, thinking_level))
            .and_then(|m| normalize_plain_model(Some(&m)))
            .filter(|m| split_window_tag(m).is_none());
        if let Some(m) = cli_model {
            argv.extend(["--model".to_string(), m]);
        }
        argv.push("--prompt-interactive".to_string());
        argv.push(muse_prompt_argument(prompt));
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for AntigravityCliAdapter {}

impl Screen for AntigravityCliAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &AGY_STARTUP_RULES
    }
}

/// Wire compatibility facade over the native FerroHost Grok terminal adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct GrokCliAdapter;

impl Adapter for GrokCliAdapter {
    fn vendor_id(&self) -> &'static str {
        GrokTerminalAdapter.vendor_id()
    }
}

impl Launch for GrokCliAdapter {
    fn default_binary(&self) -> &str {
        GrokTerminalAdapter.default_binary()
    }

    fn tool_processes_descend_from_cli(&self) -> bool {
        GrokTerminalAdapter.tool_processes_descend_from_cli()
    }

    fn check_thinking_level(&self, model: Option<&str>, level: &str) -> Result<(), String> {
        GrokTerminalAdapter.check_thinking_level(model, level)
    }
}

impl VendorCliAdapter for GrokCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        GrokTerminalAdapter.binary_env_var()
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        GrokTerminalAdapter.normalize_model(requested)
    }

    fn supports_remote_control(&self) -> bool {
        GrokTerminalAdapter.supports_remote_control()
    }

    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        GrokTerminalAdapter.remote_control_args()
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let permission_args = self.launch_permission_args(&options)?;
        let mut spec = GrokTerminalAdapter.build_launch_spec(
            self.resolve_binary(home),
            model,
            thinking_level,
            prompt,
            permission_args,
            options.remote_control,
        );
        spec.env = launch_env_for_vendor(self.vendor_id(), persona, home);
        Ok(spec)
    }
}

impl Session for GrokCliAdapter {}

impl Screen for GrokCliAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        GrokTerminalAdapter.startup_prompt_rules()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MuseCliAdapter;

impl Adapter for MuseCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "muse"
    }
}

impl Launch for MuseCliAdapter {
    fn default_binary(&self) -> &str {
        "muse"
    }

    /// Muse supports `--reasoning-effort <none|minimal|low|medium|high|xhigh|max|ultra>` with or
    /// without `--model`.
    fn check_thinking_level(&self, _model: Option<&str>, level: &str) -> Result<(), String> {
        if normalize_muse_reasoning_effort(Some(level)).is_some() {
            Ok(())
        } else {
            Err(format!(
                "muse supports thinking_level {}, not `{}`",
                MUSE_REASONING_EFFORTS.join(", "),
                level.trim().to_ascii_lowercase()
            ))
        }
    }
}

impl VendorCliAdapter for MuseCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_MUSE_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        Some(normalize_muse_model(requested))
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let mut argv = vec![
            self.resolve_binary(home),
            "--model".to_string(),
            normalize_muse_model(model),
        ];
        if let Some(effort) = normalize_muse_reasoning_effort(thinking_level) {
            argv.extend(["--reasoning-effort".to_string(), effort.to_string()]);
        }
        argv.extend(perms);
        // The posture-only `auto` launch turns Muse's sandbox off, as it always has. A caller's
        // precompiled permission arguments carry the sandbox choice themselves (a preset that
        // keeps the sandbox must not be launched with it off), so nothing is added to them.
        if options.permission_args.is_none() && options.posture == Posture::Auto {
            argv.push("--disable-sandbox".to_string());
        }
        argv.push(muse_prompt_argument(prompt));
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for MuseCliAdapter {}

impl Screen for MuseCliAdapter {}

#[derive(Debug, Clone, Copy, Default)]
pub struct LemonadeCliAdapter;

impl Adapter for LemonadeCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "lemonade"
    }
}

impl Launch for LemonadeCliAdapter {
    fn default_binary(&self) -> &str {
        "lemonade"
    }
}

impl VendorCliAdapter for LemonadeCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_LEMONADE_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        normalize_plain_model(requested)
            .filter(|m| split_window_tag(m).is_none())
            .or_else(|| Some(LEMONADE_DEFAULT_CLI_MODEL.to_string()))
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        _thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let first_set = |vars: [&str; 2]| {
            vars.into_iter()
                .find_map(|var| std::env::var(var).ok().filter(|s| !s.trim().is_empty()))
        };
        let host =
            first_set(LEMONADE_HOST_VARS).unwrap_or_else(|| LEMONADE_DEFAULT_HOST.to_string());
        let port =
            first_set(LEMONADE_PORT_VARS).unwrap_or_else(|| LEMONADE_DEFAULT_PORT.to_string());
        let mut argv = vec![
            self.resolve_binary(home),
            "--no-discovery".to_string(),
            "--host".to_string(),
            host,
            "--port".to_string(),
            port,
            "chat".to_string(),
        ];
        argv.extend(perms);
        if !prompt.trim().is_empty() {
            argv.extend(["--system".to_string(), prompt.to_string()]);
        }
        argv.push(
            self.normalize_model(model)
                .unwrap_or_else(|| LEMONADE_DEFAULT_CLI_MODEL.to_string()),
        );
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for LemonadeCliAdapter {}

impl Screen for LemonadeCliAdapter {}

#[derive(Debug, Clone, Copy, Default)]
pub struct OllamaCliAdapter;

impl Adapter for OllamaCliAdapter {
    fn vendor_id(&self) -> &'static str {
        "ollama"
    }
}

impl Launch for OllamaCliAdapter {
    fn default_binary(&self) -> &str {
        "ollama"
    }
}

impl VendorCliAdapter for OllamaCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_OLLAMA_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        requested
            .map(str::trim)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 64
                    && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                    && id.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/')
                    })
            })
            .map(str::to_string)
            .or_else(|| Some(OLLAMA_DEFAULT_CLI_MODEL.to_string()))
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        _thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let perms = self.launch_permission_args(&options)?;
        let mut argv = vec![
            self.resolve_binary(home),
            "run".to_string(),
            self.normalize_model(model)
                .unwrap_or_else(|| OLLAMA_DEFAULT_CLI_MODEL.to_string()),
        ];
        argv.extend(perms);
        if !prompt.trim().is_empty() {
            argv.push(muse_prompt_argument(prompt));
        }
        Ok(LaunchSpec {
            env: launch_env_for_vendor(self.vendor_id(), persona, home),
            argv,
        })
    }
}

impl Session for OllamaCliAdapter {}

impl Screen for OllamaCliAdapter {}

// ---------------------------------------------------------------------------
// HostVendorAdapterRegistry
// ---------------------------------------------------------------------------

/// Adapt a native terminal capability to Wire's launch/admission boundary. Route registration,
/// hosted session operations and resume keep their Wire defaults.
#[derive(Debug)]
struct TerminalCliAdapter {
    terminal: Arc<dyn TerminalLaunch>,
}

impl Adapter for TerminalCliAdapter {
    fn vendor_id(&self) -> &'static str {
        self.terminal.vendor_id()
    }
}

impl Launch for TerminalCliAdapter {
    fn default_binary(&self) -> &str {
        self.terminal.default_binary()
    }

    fn check_thinking_level(&self, model: Option<&str>, level: &str) -> Result<(), String> {
        self.terminal.check_thinking_level(model, level)
    }
}

impl Session for TerminalCliAdapter {}

impl Screen for TerminalCliAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        self.terminal.startup_prompt_rules()
    }
}

impl VendorCliAdapter for TerminalCliAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        self.terminal.binary_env_var()
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        self.terminal.normalize_model(requested)
    }

    fn supports_remote_control(&self) -> bool {
        self.terminal.supports_remote_control()
    }

    fn remote_control_args(&self, _persona: &str) -> Vec<String> {
        self.terminal.remote_control_args()
    }

    fn build_launch_spec_with_options(
        &self,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
        options: VendorLaunchOptions,
    ) -> Result<LaunchSpec, String> {
        let permission_args = self.launch_permission_args(&options)?;
        let mut spec = self.terminal.build_launch_spec(
            self.resolve_binary(home),
            model,
            thinking_level,
            prompt,
            permission_args,
            options.remote_control,
        );
        spec.env = launch_env_for_vendor(self.vendor_id(), persona, home);
        Ok(spec)
    }
}

#[derive(Debug)]
pub struct HostVendorAdapterRegistry {
    adapters: BTreeMap<String, Arc<dyn VendorCliAdapter>>,
}

static VENDOR_CLI_ADAPTERS: OnceLock<HostVendorAdapterRegistry> = OnceLock::new();

impl Default for HostVendorAdapterRegistry {
    fn default() -> Self {
        let mut map: BTreeMap<String, Arc<dyn VendorCliAdapter>> = BTreeMap::new();
        let builtins: [Arc<dyn VendorCliAdapter>; 7] = [
            Arc::new(ClaudeCliAdapter),
            Arc::new(CodexCliAdapter),
            Arc::new(AntigravityCliAdapter),
            Arc::new(GrokCliAdapter),
            Arc::new(MuseCliAdapter),
            Arc::new(LemonadeCliAdapter),
            Arc::new(OllamaCliAdapter),
        ];
        for adapter in builtins {
            map.insert(adapter.vendor_id().to_string(), adapter);
        }
        Self { adapters: map }
    }
}

impl HostVendorAdapterRegistry {
    /// Compose terminal capabilities into a registry before publishing it. An adapter for an
    /// existing vendor replaces the whole Wire CLI entry, so use this for vendors whose route
    /// admission and hosted session operations use the Wire defaults.
    pub fn with_terminal_adapters(
        adapters: impl IntoIterator<Item = Arc<dyn TerminalLaunch>>,
    ) -> Self {
        let mut registry = Self::default();
        for terminal in adapters {
            let key = terminal.vendor_id().trim().to_ascii_lowercase();
            registry
                .adapters
                .insert(key, Arc::new(TerminalCliAdapter { terminal }));
        }
        registry
    }

    /// Use `registry` for global Wire and Hub CLI operations. Call before the first global
    /// lookup, list or binary probe. If there is already a global registry, return the proposed
    /// registry and keep using the original.
    pub fn install_global(registry: Self) -> Result<(), Self> {
        VENDOR_CLI_ADAPTERS.set(registry)
    }

    pub fn global() -> &'static Self {
        VENDOR_CLI_ADAPTERS.get_or_init(Self::default)
    }

    pub fn lookup(&self, vendor: &str) -> Option<Arc<dyn VendorCliAdapter>> {
        let key = vendor.trim().to_ascii_lowercase();
        self.adapters.get(&key).cloned()
    }

    pub fn list(&self) -> Vec<Arc<dyn VendorCliAdapter>> {
        self.adapters.values().cloned().collect()
    }
}

pub fn lookup_vendor_cli_adapter(vendor: &str) -> Option<Arc<dyn VendorCliAdapter>> {
    HostVendorAdapterRegistry::global().lookup(vendor)
}

/// Unknown adapters keep ancestry verification enabled.
pub fn tool_processes_descend_from_cli(vendor: &str) -> bool {
    lookup_vendor_cli_adapter(crate::identity::canonical_vendor_id(vendor))
        .is_none_or(|adapter| adapter.tool_processes_descend_from_cli())
}

pub fn list_vendor_cli_adapters() -> Vec<Arc<dyn VendorCliAdapter>> {
    HostVendorAdapterRegistry::global().list()
}

/// Default binary names (lowercased file names) of all registered CLI adapters.
pub fn vendor_cli_binaries() -> Vec<String> {
    let mut bins: Vec<String> = list_vendor_cli_adapters()
        .into_iter()
        .filter_map(|a| {
            Path::new(a.default_binary())
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .collect();
    bins.sort();
    bins.dedup();
    bins
}

// ---------------------------------------------------------------------------
// Deterministic unit <-> SessionId mapping helpers
// ---------------------------------------------------------------------------

/// Map a runtime unit or target (`"Ada:claude"`, `"muse:ada"`, `"Ada"`) onto a valid
/// `fl_host_proto::SessionId` (`"Ada.claude"`, `"muse.ada"`, `"Ada"`).
pub fn unit_to_host_session_id(unit: &str) -> Option<SessionId> {
    let trimmed = unit.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace(':', ".");
    SessionId::new(&normalized).ok()
}

/// Map a `fl_host_proto::SessionId` (`"Ada.claude"`, `"muse.ada"`, `"Ada"`) back to its
/// `session:window` or bare session string (`"Ada:claude"`, `"muse:ada"`, `"Ada"`).
pub fn host_session_id_to_unit(id: &SessionId) -> String {
    match id.as_str().split_once('.') {
        Some((session, window)) => format!("{session}:{window}"),
        None => id.as_str().to_string(),
    }
}

/// Split `target` into `(vendor, persona)` when it has the `<vendor>:<persona>` lifecycle
/// session-id shape (`"codex:kage"`, `"muse:eve"`): a registered vendor id (matched
/// case-insensitively) and a non-empty persona slug separated by a single `:`.
pub fn split_lifecycle_session_id(target: &str) -> Option<(String, &str)> {
    let (vendor, persona) = target.trim().split_once(':')?;
    if vendor.is_empty() || persona.is_empty() || persona.contains(':') {
        return None;
    }
    let spec = fl_core::lookup_vendor(&vendor.to_ascii_lowercase())?;
    Some((spec.id, persona))
}

/// Map a `<vendor>:<persona>` lifecycle session id (`"codex:kage"`, `"muse:eve"`) onto its
/// `fl_host_proto::SessionId` (`"Kage.codex"`, `"muse.eve"`) using the registry's display
/// casing for `<persona>` (`agents`).
///
/// - For `"muse:<persona>"`, the host session id is `"muse.<persona>"` (with `<persona>`
///   lowercased).
/// - For any other registered vendor, `<persona>` is looked up in `agents` (active records
///   take precedence over retired ones). When matching records disagree on `display_name`,
///   an `Err` is returned describing the ambiguity.
/// - Returns `Ok(None)` when `target` is not a `<vendor>:<persona>` lifecycle id or `<persona>`
///   is not present in `agents`.
pub fn lifecycle_id_to_host_session_id(
    target: &str,
    agents: &[fl_core::AgentRecord],
) -> Result<Option<SessionId>, String> {
    let Some((vendor, persona)) = split_lifecycle_session_id(target) else {
        return Ok(None);
    };
    if vendor == "muse" {
        return Ok(SessionId::new(&format!("muse.{}", persona.to_ascii_lowercase())).ok());
    }
    let matches_persona = |a: &&fl_core::AgentRecord| {
        a.name_key.eq_ignore_ascii_case(persona) || a.display_name.eq_ignore_ascii_case(persona)
    };
    let active: Vec<&fl_core::AgentRecord> = agents
        .iter()
        .filter(|a| a.status == fl_core::AgentStatus::Active)
        .filter(matches_persona)
        .collect();
    let candidates = if !active.is_empty() {
        active
    } else {
        agents.iter().filter(matches_persona).collect()
    };
    let mut display_names: Vec<&str> = candidates
        .into_iter()
        .map(|a| a.display_name.as_str())
        .collect();
    display_names.sort_unstable();
    display_names.dedup();
    match display_names.as_slice() {
        [] => Ok(None),
        [display] => Ok(SessionId::new(&format!("{display}.{vendor}")).ok()),
        many => Err(format!(
            "ambiguous fl-host session target `{}`: registry has multiple display casings for persona `{persona}` ({})",
            target.trim(),
            many.join(", ")
        )),
    }
}

/// Select a unique, running canonical Claude session from authoritative host summaries.
/// Opaque host ids are intentionally excluded: the summary carries no trusted vendor field.
pub(crate) fn select_claude_host_session<'a>(
    sessions: &'a [SessionSummary],
    target: &str,
) -> Result<Option<&'a SessionSummary>, &'static str> {
    let target = target.trim();
    let persona = if let Some(persona) = target.strip_prefix("claude:") {
        persona
    } else if let Some((persona, vendor)) = target.split_once('.') {
        if !vendor.eq_ignore_ascii_case("claude") {
            return Err("invalid Claude target");
        }
        persona
    } else {
        target
    };
    if persona.is_empty() || persona.contains(['.', ':']) {
        return Err("invalid Claude target");
    }
    let mut matches = sessions.iter().filter(|summary| {
        if !matches!(summary.state, ChildState::Running(_)) {
            return false;
        }
        let Some((name, vendor)) = summary.stream.session.as_str().split_once('.') else {
            return false;
        };
        !name.is_empty()
            && !name.contains(':')
            && vendor.eq_ignore_ascii_case("claude")
            && name.eq_ignore_ascii_case(persona)
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err("ambiguous Claude host session");
    }
    Ok(first)
}

/// Live `SessionId`s in `sessions` that belong to `unit`.
///
/// - `unit == ""` or `unit == "muse"` matches nothing (the shared Muse container is never a single
///   session unit).
/// - `unit` containing `:` (`"muse:ada"`, `"Ada:claude"`) matches the exact `SessionId`
///   (`"muse.ada"`, `"Ada.claude"`), and when `unit` has the `<vendor>:<persona>` lifecycle shape
///   (`"codex:kage"`, `"muse:eve"`), also matches live sessions whose `s.stream.session` is
///   `muse.<persona_lower>` (for `vendor == "muse"`) or `<SessionPersona>.<vendor>` where
///   `SessionPersona.eq_ignore_ascii_case(persona)` (for non-Muse vendors).
/// - Bare `unit` (`"Ada"`) matches `"Ada"` and any `"Ada.<window>"` (`"Ada.claude"`, etc.).
pub fn matching_live_host_sessions(sessions: &[SessionSummary], unit: &str) -> Vec<SessionId> {
    let unit = unit.trim();
    if unit.is_empty() || unit == "muse" {
        return Vec::new();
    }
    let live = sessions
        .iter()
        .filter(|s| matches!(s.state, ChildState::Running(_)));
    if unit.contains(':') {
        let wanted = unit_to_host_session_id(unit);
        let lifecycle = split_lifecycle_session_id(unit);
        return live
            .filter(|s| {
                if wanted.as_ref() == Some(&s.stream.session) {
                    return true;
                }
                if let Some((ref vendor, persona)) = lifecycle {
                    if vendor == "muse" {
                        let expected = format!("muse.{}", persona.to_ascii_lowercase());
                        return s.stream.session.as_str() == expected;
                    }
                    if let Some((sess_persona, sess_vendor)) =
                        s.stream.session.as_str().split_once('.')
                    {
                        return sess_vendor == vendor.as_str()
                            && sess_persona.eq_ignore_ascii_case(persona);
                    }
                }
                false
            })
            .map(|s| s.stream.session.clone())
            .collect();
    }
    live.filter(|s| {
        let id = s.stream.session.as_str();
        id == unit
            || id
                .strip_prefix(unit)
                .is_some_and(|rest| rest.starts_with('.'))
    })
    .map(|s| s.stream.session.clone())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_host_proto::{
        ChildRecord, HostInstance, InputState, SessionEpoch, SessionMode, SpawnKind, StreamId,
    };

    #[test]
    fn global_terminal_install_after_first_use_keeps_the_embedded_default() {
        let before = lookup_vendor_cli_adapter("antigravity").unwrap();
        assert!(
            HostVendorAdapterRegistry::install_global(HostVendorAdapterRegistry::default())
                .is_err()
        );
        let after = lookup_vendor_cli_adapter("antigravity").unwrap();
        assert!(Arc::ptr_eq(&before, &after));
        assert_eq!(
            after.normalize_model(Some("argon")),
            Some("gemini-4-argon-medium".into())
        );
    }

    /// Every CLI launch spec builder puts the caller's precompiled permission arguments where
    /// its permission flags go, and compiles or adds none of its own: neither a `bypass` posture
    /// beside them (a bypass flag) nor the `auto` posture (Muse's `--disable-sandbox`) adds a
    /// flag. The resume builder (Claude) does the same.
    #[test]
    fn precompiled_permission_args_replace_the_posture_flags() {
        let marker = vec!["--fl-permission-marker".to_string(), "x".to_string()];
        let bypass_tokens = [
            "--dangerously-skip-permissions",
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "--always-approve",
            "--disable-approval",
            "--disable-sandbox",
            "--approve-for-me",
            "bypassPermissions",
            "danger-full-access",
            "never",
            "--permission-mode",
            "--approval-mode",
            "--sandbox",
        ];
        for posture in [Posture::Bypass, Posture::Auto] {
            let options = VendorLaunchOptions {
                remote_control: true,
                posture,
                auto_approval: None,
                permission_args: Some(marker.clone()),
            };
            let check = |vendor: &str, argv: &[String]| {
                assert!(
                    argv.windows(2).any(|w| w == marker.as_slice()),
                    "{vendor} {posture}: {argv:?}"
                );
                for token in bypass_tokens {
                    assert!(
                        !argv.iter().any(|a| a == token),
                        "{vendor} {posture}: `{token}` in {argv:?}"
                    );
                }
            };
            for adapter in list_vendor_cli_adapters() {
                let vendor = adapter.vendor_id();
                let spec = adapter
                    .build_launch_spec_with_options(
                        "ada",
                        None,
                        None,
                        "Hydrate",
                        None,
                        options.clone(),
                    )
                    .unwrap_or_else(|e| panic!("{vendor}: {e}"));
                check(vendor, &spec.argv);
            }
            let claude = lookup_vendor_cli_adapter("claude").unwrap();
            let resume = claude
                .build_resume_spec_with_options(
                    "ada",
                    "0192c3d4-5e6f-7a8b-9c0d-1e2f3a4b5c6d",
                    None,
                    None,
                    None,
                    options,
                )
                .unwrap();
            check("claude resume", &resume.argv);
        }
        // Muse in particular: the posture-only `auto` launch still turns the sandbox off, a
        // precompiled `auto` launch never does.
        let muse = lookup_vendor_cli_adapter("muse").unwrap();
        let launch = |permission_args: Option<Vec<String>>| {
            muse.build_launch_spec_with_options(
                "ada",
                None,
                None,
                "Hydrate",
                None,
                VendorLaunchOptions {
                    remote_control: false,
                    posture: Posture::Auto,
                    auto_approval: None,
                    permission_args,
                },
            )
            .unwrap()
            .argv
        };
        assert!(launch(None).iter().any(|a| a == "--disable-sandbox"));
        let workspace: Vec<String> = [
            "--approval-mode",
            "on-request",
            "--approval-judge",
            "on",
            "--sandbox-network",
            "enabled",
        ]
        .map(str::to_owned)
        .to_vec();
        let argv = launch(Some(workspace.clone()));
        assert!(!argv.iter().any(|a| a == "--disable-sandbox"), "{argv:?}");
        assert!(
            argv.windows(workspace.len())
                .any(|w| w == workspace.as_slice())
        );
    }

    /// `compile_launch_permission`: a policy compiles to per-session arguments (Claude rules in
    /// one `--settings`); axes of a posture equal `launch_permissions_with_auto_approval`; a
    /// vendor with no permission compiler refuses anything but the `auto` posture alone.
    #[test]
    fn compile_launch_permission_covers_policies_and_refuses_what_it_cannot_carry() {
        use fl_core::permissions::{
            Capability, PermissionPolicy, SandboxChoice, UnenforcedDefaults,
        };
        let mut policy = PermissionPolicy::new(Posture::AcceptEdits, SandboxChoice::VendorDefault)
            .rule(Capability::NetworkWeb, Effect::Deny, None);
        policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        let permission = LaunchPermission::Policy(policy);
        let claude = compile_launch_permission("claude", &permission, None, true).unwrap();
        assert_eq!(
            claude.args.iter().filter(|a| *a == "--settings").count(),
            1,
            "{:?}",
            claude.args
        );
        for vendor in ["claude", "codex", "grok", "muse", "antigravity", "ollama"] {
            assert_eq!(
                compile_launch_permission(
                    vendor,
                    &LaunchPermission::axes(Posture::Auto),
                    None,
                    true
                ),
                launch_permissions_with_auto_approval(vendor, Posture::Auto, None),
                "{vendor}"
            );
        }
        for refused in [
            permission.clone(),
            LaunchPermission::Axes {
                posture: Posture::Auto,
                sandbox: SandboxChoice::Off,
                auto_approval: None,
            },
        ] {
            let err = compile_launch_permission("lemonade", &refused, None, true).unwrap_err();
            assert!(err.contains("no permission compiler"), "{err}");
        }
        assert!(
            compile_launch_permission(
                "lemonade",
                &LaunchPermission::axes(Posture::Auto).or_auto_approval(Some(AutoApproval::Native)),
                None,
                false
            )
            .is_ok()
        );
    }

    /// #697: a Codex launch with `remote_control` is a `codex --remote unix://` client of the
    /// shared app-server. The `workspace` preset's hosted launch carries no `writable_roots`
    /// override; its local launch passes the empty list, which clears any root from the user's
    /// config file. A policy that needs explicit writable roots is refused under `--remote` and
    /// keeps its `-c …writable_roots=[…]` override on a local launch. The fact is set for Codex
    /// only.
    #[test]
    fn codex_remote_control_refuses_writable_roots_and_omits_the_empty_list() {
        use fl_core::permissions::{
            Capability, Pattern, PermissionPolicy, Preset, PresetPolicy, SandboxChoice,
            UnenforcedDefaults,
        };
        // The catalog `workspace` preset ("Work in the project") is the `workspace-web` rule set.
        let mut workspace = Preset::WorkspaceWeb.policy();
        workspace.posture = Posture::Auto;
        workspace.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        let workspace = LaunchPermission::Policy(workspace);
        for remote in [true, false] {
            let args = compile_launch_permission("codex", &workspace, None, remote)
                .unwrap()
                .args;
            let roots: Vec<&String> = args
                .iter()
                .filter(|a| a.contains("writable_roots"))
                .collect();
            if remote {
                assert!(roots.is_empty(), "{args:?}");
            } else {
                assert_eq!(
                    roots,
                    ["sandbox_workspace_write.writable_roots=[]"],
                    "{args:?}"
                );
            }
            assert!(
                args.iter()
                    .any(|a| a == "sandbox_workspace_write.network_access=true"),
                "{args:?}"
            );
        }

        let mut external = PermissionPolicy::new(Posture::Auto, SandboxChoice::VendorDefault).rule(
            Capability::FsWriteExternal,
            Effect::Allow,
            Some(Pattern::AbsPathGlob {
                glob: "/data/out/**".into(),
            }),
        );
        external.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        let external = LaunchPermission::Policy(external);
        let err = compile_launch_permission("codex", &external, None, true).unwrap_err();
        assert!(
            err.contains("--remote")
                && err.contains("Configure additional workspace roots on the server"),
            "{err}"
        );
        let local = compile_launch_permission("codex", &external, None, false)
            .unwrap()
            .args;
        assert!(
            local
                .iter()
                .any(|a| a == r#"sandbox_workspace_write.writable_roots=["/data/out"]"#),
            "{local:?}"
        );

        assert!(launch_facts(Vendor::Codex, true).remote_app_server);
        assert!(!launch_facts(Vendor::Codex, false).remote_app_server);
        for vendor in Vendor::ALL.into_iter().filter(|v| *v != Vendor::Codex) {
            assert!(!launch_facts(vendor, true).remote_app_server, "{vendor}");
        }
    }

    /// Launch spec with default [`VendorLaunchOptions`], which every built-in adapter supports.
    fn default_launch_spec(
        adapter: &dyn VendorCliAdapter,
        persona: &str,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        home: Option<&Path>,
    ) -> LaunchSpec {
        adapter
            .build_launch_spec_with_options(
                persona,
                model,
                thinking_level,
                prompt,
                home,
                VendorLaunchOptions::default(),
            )
            .expect("default Auto posture is supported by all built-in adapters")
    }

    fn summary(id: &str, running: bool) -> SessionSummary {
        let session = SessionId::new(id).unwrap();
        let record = ChildRecord {
            session: session.clone(),
            session_epoch: SessionEpoch(1),
            kind: SpawnKind::Pipe,
            pid: 42,
            input: InputState::Writable,
            started_at_ms: 1,
            exit: None,
            consumer_stalled: false,
        };
        SessionSummary {
            stream: StreamId {
                host: HostInstance::new([1u8; 16]),
                session,
                epoch: SessionEpoch(1),
            },
            mode: SessionMode::ReliablePipe,
            state: if running {
                ChildState::Running(record)
            } else {
                ChildState::CleanupComplete(record)
            },
            acked: 0,
            latest: 0,
            input: InputState::Writable,
        }
    }

    #[test]
    fn claude_host_selector_requires_unique_canonical_running_stream() {
        let one = summary("Ada.claude", true);
        let other_vendor = summary("Ada.codex", true);
        let stopped = summary("Ada.claude", false);
        assert_eq!(
            select_claude_host_session(&[one.clone(), other_vendor], "ada")
                .unwrap()
                .unwrap()
                .stream,
            one.stream
        );
        assert!(
            select_claude_host_session(&[stopped], "ada")
                .unwrap()
                .is_none()
        );
        assert!(select_claude_host_session(std::slice::from_ref(&one), "Ada.codex").is_err());
        assert!(
            select_claude_host_session(std::slice::from_ref(&one), "Ada.claude.extra").is_err()
        );
        assert!(select_claude_host_session(&[one.clone(), one], "ada").is_err());
    }

    #[test]
    fn registry_contains_all_seven_builtin_vendor_cli_adapters() {
        let ids: Vec<String> = list_vendor_cli_adapters()
            .into_iter()
            .map(|a| a.vendor_id().to_string())
            .collect();
        for expected in [
            "antigravity",
            "claude",
            "codex",
            "grok",
            "lemonade",
            "muse",
            "ollama",
        ] {
            assert!(ids.contains(&expected.to_string()), "missing {expected}");
            assert!(lookup_vendor_cli_adapter(expected).is_some());
        }
        let bins = vendor_cli_binaries();
        for bin in [
            "agy", "claude", "codex", "grok", "lemonade", "muse", "ollama",
        ] {
            assert!(bins.contains(&bin.to_string()), "missing bin {bin}");
        }
    }

    #[test]
    fn thinking_level_reaches_claude_codex_and_agy_launch_argv() {
        let claude = lookup_vendor_cli_adapter("claude").unwrap();
        let spec = default_launch_spec(&*claude, "ada", Some("opus"), Some("high"), "Hi", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--model",
                "opus",
                "--effort",
                "high",
                "Hi"
            ]
        );
        let spec = default_launch_spec(&*claude, "ada", None, Some(" max "), "Hi", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--effort",
                "max",
                "Hi"
            ]
        );
        // When both model and thinking_level are None, `--permission-mode` must still sit
        // between `--remote-control` and the positional prompt so Commander.js (`--remote-control [name]`)
        // never swallows the prompt as the session name.
        let spec = default_launch_spec(&*claude, "ada", None, None, "Hi", None);
        assert_eq!(
            &spec.argv[1..],
            &["--remote-control", "--permission-mode", "auto", "Hi"]
        );

        let codex = lookup_vendor_cli_adapter("codex").unwrap();
        let spec = default_launch_spec(&*codex, "ada", Some("gpt-5"), Some("xhigh"), "Hi", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--approve-for-me",
                "--remote",
                "unix://",
                "--model",
                "gpt-5",
                "-c",
                "model_reasoning_effort=\"xhigh\"",
                "Hi"
            ]
        );

        let agy = lookup_vendor_cli_adapter("antigravity").unwrap();
        let spec = default_launch_spec(
            &*agy,
            "ada",
            Some("claude-opus-4-6-thinking"),
            Some("high"),
            "Hi",
            None,
        );
        assert!(
            spec.argv
                .windows(2)
                .any(|w| w == ["--model", "claude-opus-4-6-thinking-high"]),
            "{:?}",
            spec.argv
        );

        let muse = lookup_vendor_cli_adapter("muse").unwrap();
        for effort in MUSE_REASONING_EFFORTS {
            assert!(muse.check_thinking_level(None, effort).is_ok(), "{effort}");
            assert!(
                muse.check_thinking_level(None, &effort.to_ascii_uppercase())
                    .is_ok(),
                "{effort}"
            );
        }
        assert!(muse.check_thinking_level(None, "extreme").is_err());
        let spec = default_launch_spec(&*muse, "ada", None, Some(" HIGH "), "Hi", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--model",
                MUSE_DEFAULT_MODEL,
                "--reasoning-effort",
                "high",
                "--approval-mode",
                "on-request",
                "--approval-judge",
                "on",
                "--disable-sandbox",
                "Hi"
            ]
        );
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "MUSE_NO_AUTO_UPDATE" && v == "1"),
            "{:?}",
            spec.env
        );

        // Vendors with no launch option for it ignore the level.
        for vendor in ["grok", "lemonade", "ollama"] {
            let a = lookup_vendor_cli_adapter(vendor).unwrap();
            let with = default_launch_spec(&*a, "ada", None, Some("high"), "Hi", None);
            let without = default_launch_spec(&*a, "ada", None, None, "Hi", None);
            assert_eq!(with.argv, without.argv, "{vendor}");
        }
    }

    #[test]
    fn remote_control_is_configurable_at_the_adapter_layer() {
        let off = VendorLaunchOptions {
            remote_control: false,
            posture: Posture::Auto,
            auto_approval: None,
            permission_args: None,
        };
        let claude = lookup_vendor_cli_adapter("claude").unwrap();
        assert!(claude.supports_remote_control());
        let spec_off = claude
            .build_launch_spec_with_options("ada", Some("opus"), None, "Hi", None, off.clone())
            .unwrap();
        assert_eq!(
            &spec_off.argv[1..],
            &["--permission-mode", "auto", "--model", "opus", "Hi"]
        );

        let codex = lookup_vendor_cli_adapter("codex").unwrap();
        assert!(codex.supports_remote_control());
        let spec_off = codex
            .build_launch_spec_with_options("ada", Some("gpt-5"), None, "Hi", None, off.clone())
            .unwrap();
        assert_eq!(
            &spec_off.argv[1..],
            &["--approve-for-me", "--model", "gpt-5", "Hi"]
        );

        let agy = lookup_vendor_cli_adapter("antigravity").unwrap();
        assert!(agy.supports_remote_control());
        let spec_off = agy
            .build_launch_spec_with_options("ada", Some("claude-sonnet-5-5"), None, "Hi", None, off)
            .unwrap();
        assert_eq!(
            &spec_off.argv[1..],
            &[
                "--mode",
                "auto",
                "--model",
                "claude-sonnet-5-5-medium",
                "--prompt-interactive",
                "Hi"
            ]
        );
    }

    #[test]
    fn hostile_or_empty_thinking_levels_never_reach_argv() {
        for bad in [
            "",
            "   ",
            "high; rm -rf /",
            "hi\"gh",
            "hi'gh",
            "high\nlow",
            "--model",
            "high low",
            "$(id)",
        ] {
            for vendor in ["claude", "codex", "antigravity", "muse"] {
                let a = lookup_vendor_cli_adapter(vendor).unwrap();
                let with = default_launch_spec(&*a, "ada", Some("opus"), Some(bad), "Hi", None);
                let without = default_launch_spec(&*a, "ada", Some("opus"), None, "Hi", None);
                assert_eq!(with.argv, without.argv, "{vendor} {bad:?}");
            }
        }
        assert_eq!(plain_thinking_level(Some("high")), Some("high"));
        assert_eq!(plain_thinking_level(Some("-x")), None);
    }

    #[test]
    fn seven_vendor_launch_specs_and_controls_match_contracts() {
        let claude = lookup_vendor_cli_adapter("claude").unwrap();
        let spec = default_launch_spec(&*claude, "ada", Some("opus[1m]"), None, "Hello", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--model",
                "opus[1m]",
                "Hello"
            ]
        );
        assert_eq!(claude.startup_prompt_rules().len(), 1);

        let codex = lookup_vendor_cli_adapter("codex").unwrap();
        let spec = default_launch_spec(&*codex, "ada", Some("gpt-5"), None, "Hello", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--approve-for-me",
                "--remote",
                "unix://",
                "--model",
                "gpt-5",
                "Hello"
            ]
        );
        let spec_ask = codex
            .build_launch_spec_with_options(
                "ada",
                Some("gpt-5"),
                None,
                "Hello",
                None,
                VendorLaunchOptions {
                    remote_control: true,
                    posture: Posture::Auto,
                    auto_approval: Some(AutoApproval::AskHuman),
                    permission_args: None,
                },
            )
            .unwrap();
        assert_eq!(
            &spec_ask.argv[1..],
            &[
                "-a",
                "on-request",
                "-s",
                "workspace-write",
                "-c",
                r#"approvals_reviewer="user""#,
                "--remote",
                "unix://",
                "--model",
                "gpt-5",
                "Hello"
            ]
        );
        assert!(spec.env.iter().all(|(k, _)| k != "AGENT_PERSONA"));

        let agy = lookup_vendor_cli_adapter("antigravity").unwrap();
        let spec =
            default_launch_spec(&*agy, "ada", Some("claude-sonnet-5-5"), None, "Hello", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--mode",
                "auto",
                "--remote-control",
                "--model",
                "claude-sonnet-5-5-medium",
                "--prompt-interactive",
                "Hello"
            ]
        );
        assert_eq!(agy.startup_prompt_rules().len(), 1);
        assert_eq!(
            agy.startup_prompt_rules()[0].match_text,
            AGY_PROJECT_TRUST_PROMPT
        );
        assert_eq!(agy.startup_prompt_rules()[0].response_keys, "Enter");
        assert!(!agy.startup_prompt_rules()[0].warn_on_miss);
        for alias in [
            "argon-4.0",
            "argon-4.0-medium",
            "argon-4",
            "argon",
            "gemini-4.0-argon",
            "gemini-4-argon",
        ] {
            assert_eq!(agy_cli_model_id(alias, None), "gemini-4-argon-medium");
            assert_eq!(agy_cli_model_id(alias, Some("high")), "gemini-4-argon-high");
        }

        let grok = lookup_vendor_cli_adapter("grok").unwrap();
        let spec = default_launch_spec(&*grok, "ada", Some("grok-4"), None, "-start", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--permission-mode",
                "auto",
                "--model",
                "grok-4",
                "Prompt: -start"
            ]
        );
        assert_eq!(grok.startup_prompt_rules().len(), 1);
        assert!(grok.startup_prompt_rules()[0].warn_on_miss);

        let muse = lookup_vendor_cli_adapter("muse").unwrap();
        let spec = default_launch_spec(&*muse, "ada", None, None, "Hello", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--model",
                MUSE_DEFAULT_MODEL,
                "--approval-mode",
                "on-request",
                "--approval-judge",
                "on",
                "--disable-sandbox",
                "Hello"
            ]
        );
        let spec_muse_ask = muse
            .build_launch_spec_with_options(
                "ada",
                None,
                None,
                "Hello",
                None,
                VendorLaunchOptions {
                    remote_control: true,
                    posture: Posture::Auto,
                    auto_approval: Some(AutoApproval::AskHuman),
                    permission_args: None,
                },
            )
            .unwrap();
        assert_eq!(
            &spec_muse_ask.argv[1..],
            &[
                "--model",
                MUSE_DEFAULT_MODEL,
                "--approval-mode",
                "on-request",
                "--approval-judge",
                "off",
                "--disable-sandbox",
                "Hello"
            ]
        );
        for non_auto in [Posture::Ask, Posture::AcceptEdits] {
            let spec_non_auto = muse
                .build_launch_spec_with_options(
                    "ada",
                    None,
                    None,
                    "Hello",
                    None,
                    VendorLaunchOptions {
                        remote_control: true,
                        posture: non_auto,
                        auto_approval: None,
                        permission_args: None,
                    },
                )
                .unwrap();
            assert!(
                !spec_non_auto.argv.iter().any(|a| a == "--disable-sandbox"),
                "muse {non_auto} must keep the sandbox: {:?}",
                spec_non_auto.argv
            );
        }
        let spec_muse_plan = muse.build_launch_spec_with_options(
            "ada",
            None,
            None,
            "Hello",
            None,
            VendorLaunchOptions {
                remote_control: true,
                posture: Posture::Plan,
                auto_approval: None,
                permission_args: None,
            },
        );
        assert!(spec_muse_plan.is_err());

        let lemonade = lookup_vendor_cli_adapter("lemonade").unwrap();
        let spec = default_launch_spec(&*lemonade, "ada", None, None, "System prompt", None);
        assert_eq!(
            &spec.argv[1..],
            &[
                "--no-discovery",
                "--host",
                "127.0.0.1",
                "--port",
                "13305",
                "chat",
                "--system",
                "System prompt",
                LEMONADE_DEFAULT_CLI_MODEL
            ]
        );

        let ollama = lookup_vendor_cli_adapter("ollama").unwrap();
        let spec = default_launch_spec(&*ollama, "ada", None, None, "Hello ollama", None);
        assert_eq!(
            &spec.argv[1..],
            &["run", OLLAMA_DEFAULT_CLI_MODEL, "Hello ollama"]
        );
    }

    #[test]
    fn claude_host_resolution_never_selects_a_competing_vendor() {
        let codex = summary("fixture.codex", true);
        let claude = summary("fixture.claude", true);
        let unit = crate::dispatcher::claude_host_target("fixture").unwrap();
        assert_eq!(
            matching_live_host_sessions(&[codex.clone(), claude], &unit),
            vec![SessionId::new("fixture.claude").unwrap()]
        );
        assert!(matching_live_host_sessions(&[codex], &unit).is_empty());
        assert_eq!(
            crate::dispatcher::claude_host_target("fixture.claude"),
            Some(unit)
        );
        assert!(crate::dispatcher::claude_host_target("fixture.codex").is_none());
        assert!(crate::dispatcher::claude_host_target("").is_none());
    }

    #[test]
    fn unit_and_session_id_round_trip_and_match_live_sessions() {
        let id = unit_to_host_session_id("Ada:claude").unwrap();
        assert_eq!(id.as_str(), "Ada.claude");
        assert_eq!(host_session_id_to_unit(&id), "Ada:claude");

        let sessions = vec![
            summary("Ada.claude", true),
            summary("muse.ada", true),
            summary("muse.bob", false),
            summary("Ada2.claude", true),
        ];
        assert_eq!(
            matching_live_host_sessions(&sessions, "Ada"),
            vec![SessionId::new("Ada.claude").unwrap()]
        );
        assert_eq!(
            matching_live_host_sessions(&sessions, "Ada:claude"),
            vec![SessionId::new("Ada.claude").unwrap()]
        );
        assert_eq!(
            matching_live_host_sessions(&sessions, "claude:ada"),
            vec![SessionId::new("Ada.claude").unwrap()]
        );
        assert_eq!(
            matching_live_host_sessions(&sessions, "CLAUDE:Ada"),
            vec![SessionId::new("Ada.claude").unwrap()]
        );
        assert_eq!(
            matching_live_host_sessions(&sessions, "muse:ada"),
            vec![SessionId::new("muse.ada").unwrap()]
        );
        assert_eq!(
            matching_live_host_sessions(&sessions, "Muse:Ada"),
            vec![SessionId::new("muse.ada").unwrap()]
        );
        assert!(matching_live_host_sessions(&sessions, "muse:bob").is_empty());
        assert!(matching_live_host_sessions(&sessions, "muse").is_empty());
    }

    #[test]
    fn lifecycle_id_to_host_session_id_uses_registry_display_casing_and_refuses_ambiguity() {
        use fl_core::{AgentId, AgentRecord, AgentRole, AgentStatus, At, Iri};

        let make_agent =
            |id: u64, name_key: &str, display_name: &str, status: AgentStatus| AgentRecord {
                id: AgentId(Iri::parse(&format!("urn:test:agent:{id}")).unwrap()),
                name_key: name_key.to_string(),
                display_name: display_name.to_string(),
                email: format!("{name_key}@artificialhumanity.io"),
                project: "ferroloop".to_string(),
                role: AgentRole::Assistant,
                extra_areas: Vec::new(),
                status,
                updated_at: At::from_unix_millis(1),
                by: "owner".to_string(),
            };

        let agents = vec![
            make_agent(1, "kage", "Kage", AgentStatus::Active),
            make_agent(2, "jarvis", "JARVIS", AgentStatus::Active),
            make_agent(3, "jarvis", "Jarvis", AgentStatus::Retired),
        ];

        assert_eq!(
            split_lifecycle_session_id("codex:kage"),
            Some(("codex".to_string(), "kage"))
        );
        assert_eq!(
            split_lifecycle_session_id("codex:Kage"),
            Some(("codex".to_string(), "Kage"))
        );
        assert_eq!(
            split_lifecycle_session_id("CODEX:kage"),
            Some(("codex".to_string(), "kage"))
        );
        assert_eq!(
            split_lifecycle_session_id("Muse:Eve"),
            Some(("muse".to_string(), "Eve"))
        );
        assert_eq!(split_lifecycle_session_id("Kage:codex"), None);
        assert_eq!(
            lifecycle_id_to_host_session_id("codex:kage", &agents).unwrap(),
            Some(SessionId::new("Kage.codex").unwrap())
        );
        assert_eq!(
            lifecycle_id_to_host_session_id("CODEX:Kage", &agents).unwrap(),
            Some(SessionId::new("Kage.codex").unwrap())
        );
        // Active record wins over retired record with older casing.
        assert_eq!(
            lifecycle_id_to_host_session_id("claude:jarvis", &agents).unwrap(),
            Some(SessionId::new("JARVIS.claude").unwrap())
        );
        // Muse keeps `muse.<persona>` lowercased.
        assert_eq!(
            lifecycle_id_to_host_session_id("muse:eve", &[]).unwrap(),
            Some(SessionId::new("muse.eve").unwrap())
        );
        assert_eq!(
            lifecycle_id_to_host_session_id("Muse:Eve", &[]).unwrap(),
            Some(SessionId::new("muse.eve").unwrap())
        );
        // Unregistered non-Muse persona returns None.
        assert_eq!(
            lifecycle_id_to_host_session_id("codex:unknown", &agents).unwrap(),
            None
        );
        // Conflicting active display casings refuse on ambiguity.
        let conflicting = vec![
            make_agent(10, "kage", "Kage", AgentStatus::Active),
            make_agent(11, "kage", "KAGE", AgentStatus::Active),
        ];
        let err = lifecycle_id_to_host_session_id("codex:kage", &conflicting).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
    }

    #[test]
    fn vendor_posture_matrix_emits_bypass_only_on_bypass_and_refuses_unsupported() {
        const BYPASS_FLAGS: [&str; 7] = [
            "--yolo",
            "--disable-approval",
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "--dangerously-bypass-approvals-and-sandbox",
            "--always-approve",
            "bypassPermissions",
        ];
        let has_bypass = |argv: &[String]| {
            argv.iter().any(|a| BYPASS_FLAGS.contains(&a.as_str()))
                || argv.windows(2).any(|w| w == ["-a", "never"])
        };

        let all_postures = [
            Posture::Ask,
            Posture::AcceptEdits,
            Posture::Auto,
            Posture::Plan,
            Posture::Bypass,
        ];
        for vendor in [
            "claude",
            "codex",
            "antigravity",
            "grok",
            "muse",
            "lemonade",
            "ollama",
        ] {
            let adapter = lookup_vendor_cli_adapter(vendor).unwrap();
            for posture in all_postures {
                let res = adapter.check_posture_with_auto_approval(posture, None);
                let unsupported = matches!(
                    (vendor, posture),
                    ("codex", Posture::Ask)
                        | ("antigravity", Posture::Ask)
                        | ("muse", Posture::Plan)
                ) || (matches!(vendor, "lemonade" | "ollama")
                    && posture != Posture::Auto);
                let spec_res = adapter.build_launch_spec_with_options(
                    "ada",
                    None,
                    None,
                    "Hydrate",
                    None,
                    VendorLaunchOptions {
                        remote_control: true,
                        posture,
                        auto_approval: None,
                        permission_args: None,
                    },
                );
                if unsupported {
                    let err = res
                        .err()
                        .unwrap_or_else(|| panic!("{vendor} {posture} must be refused"));
                    assert!(!err.is_empty(), "{vendor} {posture}");
                    let spec_err = spec_res.err().unwrap_or_else(|| {
                        panic!("{vendor} {posture} launch spec must fail closed")
                    });
                    assert_eq!(spec_err, err, "{vendor} {posture}");
                    continue;
                }
                let perms = res
                    .unwrap_or_else(|e| panic!("{vendor} {posture} must be supported, got: {e}"));
                assert!(!perms.receipts.is_empty(), "{vendor} {posture}");
                for receipt in &perms.receipts {
                    assert!(!receipt.summary.is_empty(), "{vendor} {posture}");
                }
                let spec = spec_res.unwrap_or_else(|e| {
                    panic!("{vendor} {posture} launch spec must succeed, got: {e}")
                });
                assert_eq!(
                    has_bypass(&spec.argv),
                    posture == Posture::Bypass && !matches!(vendor, "lemonade" | "ollama"),
                    "{vendor} {posture}: {:?}",
                    spec.argv
                );
                assert!(
                    !spec
                        .argv
                        .iter()
                        .any(|a| a == "--yolo" || a == "--always-approve"),
                    "{vendor} {posture} must never emit --yolo or --always-approve: {:?}",
                    spec.argv
                );
            }
        }
    }

    #[test]
    fn claude_cli_adapter_exposes_resume_spec_and_transcript_preflight_fallback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let claude = lookup_vendor_cli_adapter("claude").expect("claude cli adapter");

        // Rejects empty and flag-like session IDs on resume.
        assert!(
            claude
                .build_resume_spec_with_options(
                    "ferris",
                    "   ",
                    None,
                    None,
                    Some(tmp.path()),
                    VendorLaunchOptions::default(),
                )
                .is_err()
        );
        assert!(
            claude
                .build_resume_spec_with_options(
                    "ferris",
                    "--continue",
                    None,
                    None,
                    Some(tmp.path()),
                    VendorLaunchOptions::default(),
                )
                .is_err()
        );

        let uuid = "019d8f34-89cd-7e43-8a66-31f3b49788b7";
        let resume_spec = claude
            .build_resume_spec_with_options(
                "kayla",
                uuid,
                Some("claude-sonnet-4-5[200k]"),
                Some("MAX"),
                Some(tmp.path()),
                VendorLaunchOptions::default(),
            )
            .unwrap();
        assert_eq!(
            &resume_spec.argv[1..],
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

        let bound_launch = claude
            .build_launch_spec_with_session_options(
                "ferris",
                Some(uuid),
                Some("opus[1m]"),
                Some("high"),
                "Hydrate",
                Some(tmp.path()),
                VendorLaunchOptions::default(),
            )
            .unwrap();
        assert_eq!(
            &bound_launch.argv[1..],
            &[
                "--remote-control",
                "--permission-mode",
                "auto",
                "--session-id",
                uuid,
                "--name",
                "Ferris",
                "--model",
                "opus[1m]",
                "--effort",
                "high",
                "Hydrate",
            ]
        );

        // Archived-only transcript is ignored by active lookup.
        let archived_dir = tmp.path().join(".claude/archived/ferroloop");
        std::fs::create_dir_all(&archived_dir).unwrap();
        std::fs::write(
            archived_dir.join(format!("{uuid}.jsonl")),
            r#"{"uuid":"1","type":"user","content":"archived"}"#,
        )
        .unwrap();
        assert_eq!(
            claude
                .find_active_session_transcript_path(tmp.path(), uuid)
                .unwrap(),
            None
        );

        // Active transcript lookup, tail repair, and post-compaction estimation work via VendorCliAdapter.
        let proj_dir = tmp.path().join(".claude/projects/ferroloop");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let active_path = proj_dir.join(format!("{uuid}.jsonl"));
        let line = r#"{"uuid":"a-1","type":"assistant","message":{"model":"claude-opus-5-5","role":"assistant","usage":{"input_tokens":5,"cache_creation_input_tokens":10,"cache_read_input_tokens":100},"content":[{"type":"text","text":"ok"}]}}"#;
        std::fs::write(&active_path, format!("{line}\n{{\"partial\":")).unwrap();

        let found = claude
            .find_active_session_transcript_path(tmp.path(), uuid)
            .unwrap()
            .expect("active transcript");
        assert_eq!(found, active_path);
        assert_eq!(
            claude.repair_session_transcript_tail(&found).unwrap(),
            b"{\"partial\":".len()
        );
        let ctx = claude.estimate_post_compaction_context(&found).unwrap();
        assert_eq!(ctx.turn_count, 1);
        assert_eq!(ctx.latest_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(ctx.active_context_tokens, Some(115));

        // Non-Claude CLI adapters report Unsupported for resume & transcript preflight.
        let grok = lookup_vendor_cli_adapter("grok").expect("grok cli adapter");
        assert!(
            grok.build_resume_spec_with_options(
                "ferris",
                uuid,
                None,
                None,
                Some(tmp.path()),
                VendorLaunchOptions::default(),
            )
            .is_err()
        );
        assert!(matches!(
            grok.find_active_session_transcript_path(tmp.path(), uuid),
            Err(VendorAdapterError::Unsupported { .. })
        ));
    }
}
