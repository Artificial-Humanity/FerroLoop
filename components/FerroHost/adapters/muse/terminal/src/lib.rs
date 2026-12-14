//! Native terminal behavior for the interactive Muse CLI.

use ferrohost_contracts::argv::{is_plain_model_id, positional_prompt_argument};
use ferrohost_contracts::{
    Adapter, ComposerGeometry, Launch, LaunchSpec, Posture, ReadinessEvidence, Screen,
    ScreenBlockerEvidence, TerminalLaunch,
};

/// The environment entry that suppresses the native launcher's background updater.
pub const AUTO_UPDATE_DISABLED_ENV: (&str, &str) = ("MUSE_NO_AUTO_UPDATE", "1");

/// The model the Muse launcher sends when no model is chosen.
pub const MUSE_DEFAULT_MODEL: &str = "muse-wonder-full-1.0";
const MUSE_WONDER_MODEL: &str = "muse-wonder-1.0";
const MUSE_SPARK_MODEL: &str = "muse-spark-1.3";

/// Built-in model IDs accepted by the CLI, with the launch default first.
pub const MUSE_CATALOG_MODELS: [&str; 3] =
    [MUSE_DEFAULT_MODEL, MUSE_WONDER_MODEL, MUSE_SPARK_MODEL];

/// Effort tiers in the order the native CLI accepts them.
pub const TIER_ORDER: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Native launch behavior for the interactive `muse` CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct MuseTerminalAdapter;

impl MuseTerminalAdapter {
    /// Native geometry used to locate the terminal composer.
    pub const COMPOSER_GEOMETRY: ComposerGeometry = ComposerGeometry::RuleDelimited;

    /// Whether the composer expects bracketed paste for inserted text.
    pub const COMPOSER_PASTE_BRACKETED: bool = false;

    /// Rows that represent an empty composer between the surrounding rules.
    pub const EMPTY_COMPOSER_ROWS: &[&str] = &["❯ "];

    /// Whether a raw terminal line contains the opening of a native paste marker.
    pub fn contains_paste_marker(line: &str) -> bool {
        line.contains(PASTE_MARKER_OPEN)
    }

    /// Whether a raw terminal line starts with the opening of a native paste marker.
    pub fn starts_with_paste_marker(line: &str) -> bool {
        line.starts_with(PASTE_MARKER_OPEN)
    }
}

const PASTE_MARKER_OPEN: &str = "[Pasted Content";

/// Native paste marker after the caller removes screen whitespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactPasteMarker<'a> {
    Counted { chars: usize, rest: &'a str },
    Bare { rest: &'a str },
}

/// Read a leading compact marker and preserve the trailing text verbatim.
pub fn strip_compact_paste_marker(text: &str) -> Option<CompactPasteMarker<'_>> {
    let after_open = text.strip_prefix("[PastedContent")?;
    if let Some(rest) = after_open.strip_prefix(']') {
        return Some(CompactPasteMarker::Bare { rest });
    }
    let digit_bytes = after_open.bytes().take_while(u8::is_ascii_digit).count();
    if digit_bytes == 0 {
        return None;
    }
    let chars = after_open[..digit_bytes].parse::<usize>().ok()?;
    if chars == 0 {
        return None;
    }
    let after_digits = &after_open[digit_bytes..];
    let rest = after_digits
        .strip_prefix("chars]")
        .or_else(|| after_digits.strip_prefix("char]"))?;
    Some(CompactPasteMarker::Counted { chars, rest })
}

impl Adapter for MuseTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        "muse"
    }
}

impl Launch for MuseTerminalAdapter {
    fn default_binary(&self) -> &str {
        "muse"
    }

    fn check_thinking_level(&self, _model: Option<&str>, level: &str) -> Result<(), String> {
        if normalize_muse_reasoning_effort(Some(level)).is_some() {
            Ok(())
        } else {
            Err(format!(
                "muse supports thinking_level {}, not `{}`",
                TIER_ORDER.join(", "),
                level.trim().to_ascii_lowercase()
            ))
        }
    }
}

impl Screen for MuseTerminalAdapter {
    fn readiness_evidence(&self, normalized_screen: &str) -> Option<ReadinessEvidence> {
        Some(ReadinessEvidence {
            blocker: screen_is_hook_trust_dialog(normalized_screen)
                .then_some(ScreenBlockerEvidence::Dialog),
            activity: None,
        })
    }
}

impl TerminalLaunch for MuseTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_MUSE_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        Some(normalize_muse_model(requested))
    }

    fn supports_remote_control(&self) -> bool {
        false
    }

    fn remote_control_args(&self) -> Vec<String> {
        Vec::new()
    }

    fn posture_only_launch_args(&self, posture: Posture) -> &'static [&'static str] {
        match posture {
            Posture::Auto => &["--disable-sandbox"],
            _ => &[],
        }
    }

    fn build_launch_spec(
        &self,
        binary: String,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        permission_args: Vec<String>,
        _remote_control: bool,
    ) -> LaunchSpec {
        let mut argv = vec![binary, "--model".to_owned(), normalize_muse_model(model)];
        if let Some(effort) = normalize_muse_reasoning_effort(thinking_level) {
            argv.extend(["--reasoning-effort".to_owned(), effort.to_owned()]);
        }
        argv.extend(permission_args);
        argv.push(positional_prompt_argument(prompt));
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

/// The model ID to pass to `muse --model`.
pub fn normalize_muse_model(requested: Option<&str>) -> String {
    let model = requested.map_or("", str::trim);
    if let Some(id) = MUSE_CATALOG_MODELS
        .into_iter()
        .find(|id| id.eq_ignore_ascii_case(model))
    {
        return id.to_owned();
    }
    // The CLI requires versioned IDs for these known aliases.
    match model.to_ascii_lowercase().as_str() {
        "muse-wonder-full" => MUSE_DEFAULT_MODEL,
        "muse-wonder" => MUSE_WONDER_MODEL,
        "muse-spark" => MUSE_SPARK_MODEL,
        _ if is_plain_model_id(model) => model,
        _ => MUSE_DEFAULT_MODEL,
    }
    .to_owned()
}

/// The canonical `muse --reasoning-effort` tier, if supported.
pub fn normalize_muse_reasoning_effort(level: Option<&str>) -> Option<&'static str> {
    let level = level?.trim();
    TIER_ORDER
        .into_iter()
        .find(|tier| tier.eq_ignore_ascii_case(level))
}

/// Whether a normalized Muse screen shows the hook-trust dialog.
pub fn screen_is_hook_trust_dialog(cleaned: &str) -> bool {
    // Muse places its hook-trust choices at the bottom, separated from the title by blank rows.
    let mut lines = cleaned
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(12);
    lines.next() == Some("Up/Down to choose, Enter to confirm. Esc continues without trusting.")
        && lines
            .by_ref()
            .take(3)
            .map(|line| line.strip_prefix("⟩ ").unwrap_or(line))
            .eq([
                "3. Continue without trusting",
                "2. Trust all and continue",
                "1. Review hooks",
            ])
        && lines.any(|line| line == "Review plugin hooks")
}

// Complete composer placeholder hint set extracted from the installed Muse build
// Muse Code 1.4.18 (1.4.18-R8587.1), binary `~/.local/bin/muse-bin-1.4.18-R8587.1`
// (strings table adjacent to `/resume reopens a past session (--last for the latest)`).
const MUSE_HINTS: &[&str] = &[
    "Type @ to search and insert workspace file paths",
    "Start a message with ! to run a shell command yourself",
    "Paste an image with Ctrl+V \u{2014} file paths and URLs work too",
    "Press Alt+V to dictate instead of typing",
    "Tab queues or steers while a run is active",
    "Press ? on an empty composer to see keyboard shortcuts",
    "Press Ctrl+O to expand collapsed tool output",
    "/side asks a quick question without touching this thread",
    "/fork branches the conversation from the latest point",
    "/goal pins a session objective with a progress bar",
    "/resume reopens a past session (--last for the latest)",
    "Ask to 'use a workflow' to fan out parallel agents on big tasks",
    "Say 'use a workflow' to fan out agents on big tasks",
    "Ask to monitor a running build or log and get pinged on changes",
    "/agent opens the subagent command center",
    "/tasks shows workflows, subagents and terminals in one place",
    "/loop 10m <prompt> schedules a recurring prompt",
    "Ctrl+B sends the selected task to the background queue",
    "/skills browses ready-made skills for repeatable procedures",
    "/plugins marketplace installs new commands and skills",
    "/effort adjusts reasoning depth vs speed",
    "/usage shows this session's token usage",
    "/export saves the conversation to a text file",
];

/// Whether composer text exactly matches a native Muse placeholder.
pub fn is_muse_placeholder_hint(text: &str) -> bool {
    MUSE_HINTS.contains(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capability_exposes_the_native_binary_with_no_remote_control_or_startup_rules() {
        let adapter: &dyn TerminalLaunch = &MuseTerminalAdapter;
        assert_eq!(adapter.vendor_id(), "muse");
        assert_eq!(adapter.default_binary(), "muse");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_MUSE_BIN"));
        assert!(!adapter.supports_remote_control());
        assert!(adapter.remote_control_args().is_empty());
        assert!(adapter.startup_prompt_rules().is_empty());
    }

    #[test]
    fn hook_trust_requires_the_dialog_at_the_bottom_of_the_screen() {
        let modal = "Review plugin hooks\n\n1. Review hooks\n⟩ 2. Trust all and continue\n3. Continue without trusting\nUp/Down to choose, Enter to confirm. Esc continues without trusting.";
        assert!(screen_is_hook_trust_dialog(modal));
        assert!(!screen_is_hook_trust_dialog(&format!("{modal}\n❯ ")));
        assert!(!screen_is_hook_trust_dialog(
            &modal.replace("Review plugin hooks", "Output")
        ));
        assert!(!screen_is_hook_trust_dialog(
            &modal.replace("1. Review hooks", "1. Cancel")
        ));
    }

    #[test]
    fn composer_placeholder_requires_an_exact_native_hint() {
        let slash_hint = "/resume reopens a past session (--last for the latest)";
        let image_hint = "Paste an image with Ctrl+V — file paths and URLs work too";
        for hint in [slash_hint, image_hint] {
            assert!(is_muse_placeholder_hint(hint), "{hint:?}");
        }
        for draft in [
            "/review the open PR please",
            "/resume reopens a past session",
            "/Resume reopens a past session (--last for the latest)",
            " /resume reopens a past session (--last for the latest)",
            "/resume reopens a past session (--last for the latest) ",
            "Paste an image with Ctrl+V - file paths and URLs work too",
        ] {
            assert!(!is_muse_placeholder_hint(draft), "{draft:?}");
        }
    }

    #[test]
    fn compact_paste_markers_require_exact_spelling_and_preserve_the_suffix() {
        assert_eq!(
            strip_compact_paste_marker("[PastedContent] text"),
            Some(CompactPasteMarker::Bare { rest: " text" })
        );
        assert_eq!(
            strip_compact_paste_marker("[PastedContent002chars]⚙"),
            Some(CompactPasteMarker::Counted {
                chars: 2,
                rest: "⚙"
            })
        );
        assert_eq!(
            strip_compact_paste_marker("[PastedContent1char]"),
            Some(CompactPasteMarker::Counted { chars: 1, rest: "" })
        );
        for text in [
            "[PastedContent0chars]",
            "[PastedContent９chars]",
            "[PastedContent+2chars]",
            "[PastedContent2chars",
            "[PastedContent2bytes]",
            " [PastedContent2chars]",
            "[Pasted Content 2 chars]",
        ] {
            assert_eq!(strip_compact_paste_marker(text), None, "{text:?}");
        }
        assert_eq!(
            strip_compact_paste_marker(&format!("[PastedContent{}0chars]", usize::MAX)),
            None
        );
    }

    #[test]
    fn raw_paste_markers_keep_their_broad_partial_prefix() {
        assert!(MuseTerminalAdapter::starts_with_paste_marker(
            "[Pasted Content"
        ));
        assert!(MuseTerminalAdapter::contains_paste_marker(
            "x [Pasted Content 2"
        ));
        assert!(!MuseTerminalAdapter::starts_with_paste_marker(
            "x [Pasted Content 2"
        ));
        assert!(!MuseTerminalAdapter::contains_paste_marker(
            "[PastedContent2chars]"
        ));
    }

    #[test]
    fn terminal_model_canonicalizes_catalog_ids_and_aliases_and_keeps_plain_ids() {
        let longest = "m".repeat(64);
        let too_long = "m".repeat(65);
        let cases = [
            (None, MUSE_DEFAULT_MODEL),
            (Some("  "), MUSE_DEFAULT_MODEL),
            (Some(" MUSE-WONDER-FULL "), MUSE_DEFAULT_MODEL),
            (Some(" MUSE-WONDER-1.0 "), "muse-wonder-1.0"),
            (Some("Muse-Wonder"), "muse-wonder-1.0"),
            (Some(" MUSE-SPARK-1.3 "), "muse-spark-1.3"),
            (Some("muse-SPARK"), "muse-spark-1.3"),
            (Some(" Acme_custom-1.0 \n"), "Acme_custom-1.0"),
            (Some(longest.as_str()), longest.as_str()),
            (Some(too_long.as_str()), MUSE_DEFAULT_MODEL),
            (Some("--help"), MUSE_DEFAULT_MODEL),
            (Some("other model"), MUSE_DEFAULT_MODEL),
            (Some("müsé"), MUSE_DEFAULT_MODEL),
            (Some("muse-spark[1m]"), MUSE_DEFAULT_MODEL),
        ];
        for (requested, expected) in cases {
            assert_eq!(
                MuseTerminalAdapter.normalize_model(requested).as_deref(),
                Some(expected),
                "{requested:?}"
            );
        }
    }

    #[test]
    fn all_native_efforts_are_accepted_without_a_model() {
        for tier in [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ] {
            let entered = format!(" {} ", tier.to_ascii_uppercase());
            assert_eq!(normalize_muse_reasoning_effort(Some(&entered)), Some(tier));
            assert_eq!(
                MuseTerminalAdapter.check_thinking_level(None, &entered),
                Ok(())
            );
        }
        assert_eq!(
            MuseTerminalAdapter.check_thinking_level(None, " EXTREME "),
            Err("muse supports thinking_level none, minimal, low, medium, high, xhigh, max, ultra, not `extreme`".to_owned())
        );
    }

    #[test]
    fn terminal_launch_places_posture_only_flags_after_compiled_permission_args() {
        let adapter = MuseTerminalAdapter;
        let mut permission_args = ["--approval-mode", "on-request", "--approval-judge", "off"]
            .map(str::to_owned)
            .to_vec();
        permission_args.extend(
            adapter
                .posture_only_launch_args(Posture::Auto)
                .iter()
                .map(|arg| (*arg).to_owned()),
        );
        let spec = adapter.build_launch_spec(
            "/path with spaces/custom-muse".to_owned(),
            Some(" Muse-Spark "),
            Some(" HIGH "),
            "--version is prompt text\ncontinued",
            permission_args,
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-muse",
                "--model",
                "muse-spark-1.3",
                "--reasoning-effort",
                "high",
                "--approval-mode",
                "on-request",
                "--approval-judge",
                "off",
                "--disable-sandbox",
                "Prompt: --version is prompt text\ncontinued",
            ]
        );
        assert!(spec.env.is_empty());
        for posture in [
            Posture::Ask,
            Posture::AcceptEdits,
            Posture::Plan,
            Posture::Bypass,
        ] {
            assert!(
                adapter.posture_only_launch_args(posture).is_empty(),
                "{posture}"
            );
        }
    }

    #[test]
    fn terminal_launch_passes_explicit_flags_and_omits_unsupported_effort() {
        let spec = MuseTerminalAdapter.build_launch_spec(
            "muse".to_owned(),
            None,
            Some("extreme"),
            " keep this prompt\nverbatim ",
            vec!["--fixture-flag".to_owned(), "fixture value".to_owned()],
            false,
        );
        assert_eq!(
            spec.argv,
            [
                "muse",
                "--model",
                MUSE_DEFAULT_MODEL,
                "--fixture-flag",
                "fixture value",
                " keep this prompt\nverbatim ",
            ]
        );
        assert!(spec.env.is_empty());
    }
}
