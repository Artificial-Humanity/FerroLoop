//! Native interactive launch and screen behavior for the Grok CLI.

use std::ops::Range;

use ferrohost_contracts::argv::{is_plain_model_id, positional_prompt_argument};
use ferrohost_contracts::{
    Adapter, Launch, LaunchSpec, ReadinessEvidence, Screen, ScreenActivityEvidence,
    StartupPromptRule, TerminalLaunch,
};

/// Default Grok executable name.
pub const GROK_BINARY: &str = "grok";

/// Arguments to update Grok Build to the latest version.
pub const SELF_UPDATE_ARGS: &[&str] = &["update"];

/// The text Grok Build prints when launching in an untrusted directory.
pub const GROK_DIRECTORY_TRUST_PROMPT: &str = "Do you trust the contents of this directory";

/// A native empty prompt row for an unframed composer.
pub const EMPTY_COMPOSER_PROMPT_ROW: &str = "> ";

static STARTUP_PROMPT_RULES: [StartupPromptRule; 1] = [StartupPromptRule {
    match_text: GROK_DIRECTORY_TRUST_PROMPT,
    response_keys: "y",
    warn_on_miss: true,
}];

/// Native launch and startup screen behavior for the interactive `grok` CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct GrokTerminalAdapter;

impl GrokTerminalAdapter {
    /// Whether the composer expects bracketed paste for inserted text.
    pub const COMPOSER_PASTE_BRACKETED: bool = false;

    /// Rows that represent an empty composer.
    pub const EMPTY_COMPOSER_ROWS: &[&str] = &[EMPTY_COMPOSER_PROMPT_ROW];
}

impl Adapter for GrokTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }
}

impl Launch for GrokTerminalAdapter {
    fn default_binary(&self) -> &str {
        GROK_BINARY
    }
}

impl Screen for GrokTerminalAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &STARTUP_PROMPT_RULES
    }

    fn readiness_evidence(&self, normalized_screen: &str) -> Option<ReadinessEvidence> {
        Some(ReadinessEvidence {
            blocker: None,
            activity: screen_is_busy(normalized_screen).then_some(ScreenActivityEvidence::Busy),
        })
    }
}

impl TerminalLaunch for GrokTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_GROK_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        let id = requested?.trim();
        is_plain_model_id(id).then(|| id.to_owned())
    }

    fn supports_remote_control(&self) -> bool {
        false
    }

    fn remote_control_args(&self) -> Vec<String> {
        Vec::new()
    }

    fn build_launch_spec(
        &self,
        binary: String,
        model: Option<&str>,
        _thinking_level: Option<&str>,
        prompt: &str,
        permission_args: Vec<String>,
        _remote_control: bool,
    ) -> LaunchSpec {
        let mut argv = vec![binary];
        argv.extend(permission_args);
        if let Some(model) = self.normalize_model(model) {
            argv.extend(["--model".to_owned(), model]);
        }
        argv.push(positional_prompt_argument(prompt));
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

/// Render a live Grok context-window switch using the raw token count.
pub fn context_window_command(tokens: u64) -> String {
    format!("/context-window {tokens}")
}

/// Whether a normalized Grok screen shows an active response.
pub fn screen_is_busy(normalized_screen: &str) -> bool {
    normalized_screen
        .lines()
        .any(|line| matches!(line.trim(), "Thinking..." | "Thinking…"))
}

/// Whether the cursor is at an empty unframed prompt on the last nonblank row.
pub fn ruleless_composer_is_empty(normalized_screen: &str, cursor: Option<(u16, u16)>) -> bool {
    let Some((cursor_row, cursor_col)) = cursor else {
        return false;
    };
    normalized_screen
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .last()
        .is_some_and(|(row, line)| {
            let prompt_col = line.chars().take_while(|c| c.is_whitespace()).count() + 1;
            line.trim() == ">"
                && usize::from(cursor_row) == row
                && (prompt_col..=prompt_col + 1).contains(&usize::from(cursor_col))
        })
}

/// Locate the last unframed prompt with a space after its glyph, including wrapped rows.
pub fn ruleless_composer_range(rows: &[&str]) -> Option<Range<usize>> {
    let prompt = rows
        .iter()
        .rposition(|row| row.trim_start().starts_with(EMPTY_COMPOSER_PROMPT_ROW))?;
    Some(prompt..rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capability_exposes_binary_startup_rule_and_unsupported_options() {
        let adapter: &dyn TerminalLaunch = &GrokTerminalAdapter;
        assert_eq!(adapter.vendor_id(), "grok");
        assert_eq!(adapter.default_binary(), "grok");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_GROK_BIN"));
        assert!(!adapter.supports_remote_control());
        assert!(adapter.remote_control_args().is_empty());
        assert_eq!(
            adapter.check_thinking_level(Some("grok-fixture"), "high"),
            Err("vendor `grok` does not support thinking_level; omit it".to_owned())
        );
        assert_eq!(
            adapter.startup_prompt_rules(),
            &[StartupPromptRule {
                match_text: "Do you trust the contents of this directory",
                response_keys: "y",
                warn_on_miss: true,
            }]
        );
    }

    #[test]
    fn busy_screen_requires_an_exact_status_line() {
        assert!(screen_is_busy("Grok\n  Thinking...  \n"));
        assert!(screen_is_busy("Grok\nThinking…\n"));
        assert!(!screen_is_busy("Grok\n> Thinking...\n"));
        assert!(!screen_is_busy("Grok\nThinking... maybe\n"));
    }

    #[test]
    fn ruleless_composer_distinguishes_cursor_emptiness_from_visible_input() {
        let empty_screen = "old output\n\u{2003}\t>\t\n \n";
        // The two leading whitespace characters count as two columns, even when multibyte.
        for col in [3, 4] {
            assert!(ruleless_composer_is_empty(empty_screen, Some((1, col))));
        }
        for cursor in [Some((1, 2)), Some((1, 5)), Some((2, 3)), None] {
            assert!(!ruleless_composer_is_empty(empty_screen, cursor));
        }
        assert_eq!(ruleless_composer_range(&[">", "  >\t"]), None);
        let rows = ["> prior", "\u{2003}> pasted", "  wrapped", ">", ""];
        assert_eq!(ruleless_composer_range(&rows), Some(1..5));
    }

    #[test]
    fn terminal_model_accepts_trimmed_plain_ids_and_rejects_window_tags() {
        let adapter = GrokTerminalAdapter;
        let longest = "g".repeat(64);
        assert_eq!(
            adapter.normalize_model(Some(&longest)).as_deref(),
            Some(longest.as_str())
        );
        assert_eq!(
            adapter
                .normalize_model(Some(" Grok-fixture_4.7 \n"))
                .as_deref(),
            Some("Grok-fixture_4.7")
        );

        let too_long = "g".repeat(65);
        for model in [
            None,
            Some(" "),
            Some(" --help "),
            Some("grok fixture"),
            Some("grök"),
            Some(&too_long),
            Some("grok-fixture[1m]"),
            Some("grok-fixture[200k]"),
            Some("grok-fixture[1M]"),
            Some("grok-fixture[1m][200k]"),
        ] {
            assert_eq!(adapter.normalize_model(model), None, "{model:?}");
        }
    }

    #[test]
    fn launch_uses_the_resolved_binary_and_precompiled_flags_in_order() {
        let spec = GrokTerminalAdapter.build_launch_spec(
            "/path with spaces/custom-grok".to_owned(),
            Some(" Grok-fixture_4.7 "),
            Some("high"),
            "--version is prompt text\ncontinued",
            vec!["--fixture-flag".to_owned(), "fixture value".to_owned()],
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-grok",
                "--fixture-flag",
                "fixture value",
                "--model",
                "Grok-fixture_4.7",
                "Prompt: --version is prompt text\ncontinued",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn launch_omits_tagged_or_absent_models_and_passes_other_prompts_verbatim() {
        for (model, prompt) in [
            (Some("grok-fixture[1m]"), " keep this prompt\nverbatim "),
            (None, ""),
        ] {
            let spec = GrokTerminalAdapter.build_launch_spec(
                "grok".to_owned(),
                model,
                None,
                prompt,
                vec![],
                false,
            );
            assert_eq!(spec.argv, ["grok", prompt]);
            assert!(spec.env.is_empty());
        }
    }
}
