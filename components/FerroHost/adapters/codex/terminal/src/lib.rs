//! Native Codex terminal launch, delivery syntax, and screen evidence.

use ferrohost_contracts::argv::{is_plain_model_id, positional_prompt_argument};
use ferrohost_contracts::{
    Adapter, ComposerGeometry, Launch, LaunchSpec, ReadinessEvidence, Screen, TerminalLaunch,
};

pub mod delivery;
pub mod screen;

/// Default Codex executable name.
pub const CODEX_BINARY: &str = "codex";
/// Arguments to run the Codex CLI's own updater.
pub const SELF_UPDATE_ARGS: &[&str] = &["update"];
/// Environment override for the Codex executable.
pub const CODEX_BINARY_ENV_VAR: &str = "FL_WIRE_CODEX_BIN";
const REMOTE_CONTROL_ARGS: [&str; 2] = ["--remote", "unix://"];

/// Arguments for the shared Codex app-server client when the launch opts into it.
pub fn remote_app_server_args(remote_control: bool) -> Option<[&'static str; 2]> {
    remote_control.then_some(REMOTE_CONTROL_ARGS)
}

/// Append Codex's shared remote, model, and effort argument groups.
pub fn extend_launch_options(
    argv: &mut Vec<String>,
    remote_control: bool,
    model: Option<&str>,
    effort: Option<&str>,
) {
    if let Some(args) = remote_app_server_args(remote_control) {
        argv.extend(args.map(str::to_owned));
    }
    if let Some(model) = model {
        argv.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort {
        argv.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort=\"{effort}\""),
        ]);
    }
}

/// Native launch behavior for the interactive `codex` CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexTerminalAdapter;

impl CodexTerminalAdapter {
    /// Native geometry used to locate the terminal composer.
    pub const COMPOSER_GEOMETRY: ComposerGeometry = ComposerGeometry::PromptBeforeFooter;

    /// Whether the composer expects bracketed paste for inserted text.
    pub const COMPOSER_PASTE_BRACKETED: bool = true;
}

impl Adapter for CodexTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }
}

impl Launch for CodexTerminalAdapter {
    fn default_binary(&self) -> &str {
        CODEX_BINARY
    }

    fn tool_processes_descend_from_cli(&self) -> bool {
        // The shared app-server can launch tools outside the CLI's process tree.
        false
    }

    fn check_thinking_level(&self, _model: Option<&str>, _level: &str) -> Result<(), String> {
        // Pass plain effort tokens through with or without an explicit model.
        Ok(())
    }
}

impl Screen for CodexTerminalAdapter {
    fn readiness_evidence(&self, normalized_screen: &str) -> Option<ReadinessEvidence> {
        Some(screen::readiness_evidence(normalized_screen))
    }
}

impl TerminalLaunch for CodexTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some(CODEX_BINARY_ENV_VAR)
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        let model = requested?.trim();
        is_plain_model_id(model).then(|| model.to_owned())
    }

    fn supports_remote_control(&self) -> bool {
        true
    }

    fn remote_control_args(&self) -> Vec<String> {
        REMOTE_CONTROL_ARGS.map(str::to_owned).to_vec()
    }

    fn build_launch_spec(
        &self,
        binary: String,
        model: Option<&str>,
        thinking_level: Option<&str>,
        prompt: &str,
        permission_args: Vec<String>,
        remote_control: bool,
    ) -> LaunchSpec {
        let mut argv = vec![binary];
        argv.extend(permission_args);
        let model = model.map(str::trim).filter(|id| is_plain_model_id(id));
        let effort = thinking_level
            .map(str::trim)
            .filter(|level| is_plain_model_id(level));
        extend_launch_options(&mut argv, remote_control, model, effort);
        argv.push(positional_prompt_argument(prompt));
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrohost_contracts::Posture;

    #[test]
    fn terminal_capabilities_match_the_interactive_cli() {
        let adapter: &dyn TerminalLaunch = &CodexTerminalAdapter;
        assert_eq!(adapter.vendor_id(), "codex");
        assert_eq!(adapter.default_binary(), "codex");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_CODEX_BIN"));
        assert!(adapter.supports_remote_control());
        assert_eq!(adapter.remote_control_args(), ["--remote", "unix://"]);
        assert!(!adapter.tool_processes_descend_from_cli());
        assert!(adapter.startup_prompt_rules().is_empty());
        for posture in [
            Posture::Ask,
            Posture::AcceptEdits,
            Posture::Auto,
            Posture::Plan,
            Posture::Bypass,
        ] {
            assert!(adapter.posture_only_launch_args(posture).is_empty());
        }
    }

    #[test]
    fn terminal_model_keeps_trimmed_plain_ids_and_omits_tagged_or_invalid_ids() {
        let adapter = CodexTerminalAdapter;
        let longest = "m".repeat(64);
        let too_long = "m".repeat(65);
        for (requested, expected) in [
            (Some(" GPT-custom_5.4 \n"), Some("GPT-custom_5.4")),
            (Some(longest.as_str()), Some(longest.as_str())),
            (None, None),
            (Some("  "), None),
            (Some(" --help "), None),
            (Some("custom model"), None),
            (Some("módel"), None),
            (Some(too_long.as_str()), None),
            (Some("gpt-5[1m]"), None),
            (Some("gpt-5[200k]"), None),
            (Some("gpt-5[1M]"), None),
        ] {
            assert_eq!(
                adapter.normalize_model(requested).as_deref(),
                expected,
                "{requested:?}"
            );
        }
    }

    #[test]
    fn remote_launch_places_precompiled_permissions_before_remote_model_and_effort() {
        let spec = CodexTerminalAdapter.build_launch_spec(
            "/path with spaces/custom-codex".to_owned(),
            Some(" GPT-custom_5.4 "),
            Some(" XHigh \n"),
            "--help is prompt text\ncontinued",
            [
                "--ask-for-approval",
                "on-request",
                "-c",
                "fixture=\"with spaces\"",
            ]
            .map(str::to_owned)
            .to_vec(),
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-codex",
                "--ask-for-approval",
                "on-request",
                "-c",
                "fixture=\"with spaces\"",
                "--remote",
                "unix://",
                "--model",
                "GPT-custom_5.4",
                "-c",
                "model_reasoning_effort=\"XHigh\"",
                "Prompt: --help is prompt text\ncontinued",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn local_launch_passes_plain_effort_without_a_model_and_keeps_the_prompt_verbatim() {
        let adapter = CodexTerminalAdapter;
        let effort = "Future_effort-2.0";
        assert_eq!(adapter.check_thinking_level(None, effort), Ok(()));
        assert_eq!(adapter.check_thinking_level(Some("gpt-5"), effort), Ok(()));
        let spec = adapter.build_launch_spec(
            "codex".to_owned(),
            Some("gpt-5[1m]"),
            Some(effort),
            " keep this prompt\nverbatim ",
            vec!["--approve-for-me".to_owned()],
            false,
        );
        assert_eq!(
            spec.argv,
            [
                "codex",
                "--approve-for-me",
                "-c",
                "model_reasoning_effort=\"Future_effort-2.0\"",
                " keep this prompt\nverbatim ",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn launch_omits_invalid_or_absent_effort_and_keeps_an_empty_prompt() {
        let too_long = "e".repeat(65);
        for level in [
            None,
            Some("   "),
            Some("--help"),
            Some("high low"),
            Some("high\nlow"),
            Some("high\""),
            Some(too_long.as_str()),
        ] {
            let spec = CodexTerminalAdapter.build_launch_spec(
                "codex".to_owned(),
                None,
                level,
                "",
                vec![],
                false,
            );
            assert_eq!(spec.argv, ["codex", ""], "{level:?}");
            assert!(spec.env.is_empty());
        }
    }
}
