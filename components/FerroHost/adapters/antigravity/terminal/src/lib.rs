//! Native terminal launch and startup prompt behavior for the Antigravity CLI.

use ferrohost_antigravity_model_evidence::{
    DEFAULT_EFFORT, MEDIUM_ONLY_MODEL, agy_cli_model_id, is_effort, split_agy_thinking_suffix,
};
use ferrohost_antigravity_route_evidence::{AGY_BINARY, VENDOR_ID};
use ferrohost_contracts::argv::{is_plain_model_id, positional_prompt_argument};
use ferrohost_contracts::{
    Adapter, ComposerGeometry, Launch, LaunchSpec, Screen, StartupPromptRule, TerminalLaunch,
};

/// The text Antigravity prints when launching in an untrusted workspace directory.
pub const AGY_PROJECT_TRUST_PROMPT: &str = "Do you trust the contents of this project?";

static STARTUP_PROMPT_RULES: [StartupPromptRule; 1] = [StartupPromptRule {
    match_text: AGY_PROJECT_TRUST_PROMPT,
    response_keys: "Enter",
    warn_on_miss: false,
}];

/// Native launch and startup screen behavior for the interactive `agy` CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct AntigravityTerminalAdapter;

impl AntigravityTerminalAdapter {
    /// Native geometry used to locate the terminal composer.
    pub const COMPOSER_GEOMETRY: ComposerGeometry = ComposerGeometry::RuleDelimited;
}

impl Adapter for AntigravityTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        VENDOR_ID
    }
}

impl Launch for AntigravityTerminalAdapter {
    fn default_binary(&self) -> &str {
        AGY_BINARY
    }

    fn check_thinking_level(&self, model: Option<&str>, level: &str) -> Result<(), String> {
        let level = level.trim().to_ascii_lowercase();
        if !is_effort(&level) {
            return Err(format!(
                "antigravity supports thinking_level low, medium or high, not `{level}`"
            ));
        }
        let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
            return Err(
                "antigravity applies thinking_level only through the model id: pass a model too"
                    .to_owned(),
            );
        };
        let (base, _) = split_agy_thinking_suffix(&model.to_ascii_lowercase());
        if base == MEDIUM_ONLY_MODEL && level != DEFAULT_EFFORT {
            return Err(format!(
                "model {MEDIUM_ONLY_MODEL} only runs at thinking_level {DEFAULT_EFFORT}, not `{level}`"
            ));
        }
        Ok(())
    }
}

impl Screen for AntigravityTerminalAdapter {
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &STARTUP_PROMPT_RULES
    }
}

impl TerminalLaunch for AntigravityTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_AGY_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        terminal_model(requested, None)
    }

    fn supports_remote_control(&self) -> bool {
        true
    }

    fn remote_control_args(&self) -> Vec<String> {
        vec!["--remote-control".to_owned()]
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
        if remote_control {
            argv.extend(self.remote_control_args());
        }
        if let Some(model) = terminal_model(model, thinking_level) {
            argv.extend(["--model".to_owned(), model]);
        }
        argv.push("--prompt-interactive".to_owned());
        argv.push(positional_prompt_argument(prompt));
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

fn terminal_model(model: Option<&str>, thinking_level: Option<&str>) -> Option<String> {
    model
        .map(|model| agy_cli_model_id(model, thinking_level))
        .filter(|id| is_plain_model_id(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capability_exposes_the_native_binary_remote_mode_and_startup_rule() {
        let adapter: &dyn TerminalLaunch = &AntigravityTerminalAdapter;
        assert_eq!(adapter.vendor_id(), "antigravity");
        assert_eq!(adapter.default_binary(), "agy");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_AGY_BIN"));
        assert!(adapter.supports_remote_control());
        assert_eq!(adapter.remote_control_args(), ["--remote-control"]);
        assert_eq!(
            adapter.startup_prompt_rules(),
            &[StartupPromptRule {
                match_text: "Do you trust the contents of this project?",
                response_keys: "Enter",
                warn_on_miss: false,
            }]
        );
    }

    #[test]
    fn launch_uses_the_resolved_binary_and_precompiled_flags_in_order() {
        let spec = AntigravityTerminalAdapter.build_launch_spec(
            "/path with spaces/custom-agy".to_owned(),
            Some(" Argon-4.0-low "),
            Some(" HIGH "),
            "--version is prompt text",
            vec!["--fixture-one".to_owned(), "--fixture-two".to_owned()],
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-agy",
                "--fixture-one",
                "--fixture-two",
                "--remote-control",
                "--model",
                "gemini-4-argon-high",
                "--prompt-interactive",
                "Prompt: --version is prompt text",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn launch_accepts_an_empty_permission_list_and_omits_nonplain_models() {
        let adapter = AntigravityTerminalAdapter;
        for model in [None, Some(""), Some(" --help "), Some("gemini[1m]")] {
            assert_eq!(adapter.normalize_model(model), None);
            let spec = adapter.build_launch_spec(
                "/home/fixture/.local/bin/agy".to_owned(),
                model,
                Some("high"),
                " keep this prompt\nverbatim ",
                vec![],
                false,
            );
            assert_eq!(
                spec.argv,
                [
                    "/home/fixture/.local/bin/agy",
                    "--prompt-interactive",
                    " keep this prompt\nverbatim ",
                ]
            );
            assert!(spec.env.is_empty());
        }
    }

    #[test]
    fn effort_check_remains_separate_from_model_normalization() {
        let adapter = AntigravityTerminalAdapter;
        assert_eq!(
            adapter.check_thinking_level(None, " UNKNOWN "),
            Err(
                "antigravity supports thinking_level low, medium or high, not `unknown`".to_owned()
            )
        );
        assert_eq!(
            adapter.check_thinking_level(Some(" "), "high"),
            Err(
                "antigravity applies thinking_level only through the model id: pass a model too"
                    .to_owned()
            )
        );
        assert_eq!(
            adapter.check_thinking_level(Some(" GPT-OSS-120B-low "), "high"),
            Err("model gpt-oss-120b only runs at thinking_level medium, not `high`".to_owned())
        );
        assert_eq!(
            adapter.check_thinking_level(Some(" GPT-OSS-120B-low "), " MEDIUM "),
            Ok(())
        );
        assert_eq!(
            adapter
                .normalize_model(Some(" GPT-OSS-120B-low "))
                .as_deref(),
            Some("gpt-oss-120b-medium")
        );
    }
}
