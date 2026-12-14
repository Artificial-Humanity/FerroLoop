//! Native interactive Ollama launch and model ID validation.

use ferrohost_contracts::argv::positional_prompt_argument;
use ferrohost_contracts::{Adapter, Launch, LaunchSpec, Screen, TerminalLaunch};

/// The id prefix of Ollama models in the `local` catalog, and the `fl-wire` launch vendor id.
pub const ENGINE: &str = "ollama";

/// Default model used when launching `ollama run` without a usable model ID.
pub const OLLAMA_DEFAULT_CLI_MODEL: &str = "llama3.2";

/// Native launch behavior for the interactive `ollama` CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct OllamaTerminalAdapter;

impl Adapter for OllamaTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        ENGINE
    }
}

impl Launch for OllamaTerminalAdapter {
    fn default_binary(&self) -> &str {
        "ollama"
    }
}

impl Screen for OllamaTerminalAdapter {}

impl TerminalLaunch for OllamaTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_OLLAMA_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        Some(model_for_run(requested).to_owned())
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
        let mut argv = vec![binary, "run".to_owned(), model_for_run(model).to_owned()];
        argv.extend(permission_args);
        if !prompt.trim().is_empty() {
            argv.push(positional_prompt_argument(prompt));
        }
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

fn model_for_run(requested: Option<&str>) -> &str {
    requested
        .map(str::trim)
        .filter(|id| launchable(id))
        .unwrap_or(OLLAMA_DEFAULT_CLI_MODEL)
}

/// Whether a trimmed model ID is valid for `ollama run`. It must be at most 64 bytes, start with
/// an ASCII letter or digit, and contain only ASCII letters, digits or `. _ - : /`.
pub fn launchable(name: &str) -> bool {
    name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capability_exposes_binary_and_unsupported_options() {
        let adapter: &dyn TerminalLaunch = &crate::OllamaTerminalAdapter;
        assert_eq!(adapter.vendor_id(), "ollama");
        assert_eq!(adapter.default_binary(), "ollama");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_OLLAMA_BIN"));
        assert!(!adapter.supports_remote_control());
        assert!(adapter.remote_control_args().is_empty());
        assert!(adapter.startup_prompt_rules().is_empty());
        assert_eq!(
            adapter.check_thinking_level(None, "high"),
            Err("vendor `ollama` does not support thinking_level; omit it".to_owned())
        );
    }

    #[test]
    fn terminal_model_trims_namespaced_tags_and_falls_back_for_invalid_ids() {
        let adapter = OllamaTerminalAdapter;
        let longest = "m".repeat(64);
        let too_long = "m".repeat(65);
        for (requested, expected) in [
            (
                Some(" \thf.co/Team/Model-v2:Q4_K_M \n"),
                "hf.co/Team/Model-v2:Q4_K_M",
            ),
            (Some(longest.as_str()), longest.as_str()),
            (Some(too_long.as_str()), "llama3.2"),
            (Some(" --help "), "llama3.2"),
            (Some("/model"), "llama3.2"),
            (Some("a model"), "llama3.2"),
            (Some("mödél"), "llama3.2"),
            (Some(" "), "llama3.2"),
            (None, "llama3.2"),
        ] {
            assert_eq!(
                adapter.normalize_model(requested).as_deref(),
                Some(expected),
                "{requested:?}"
            );
        }
    }

    #[test]
    fn terminal_launch_preserves_resolved_binary_and_argument_order() {
        let spec = OllamaTerminalAdapter.build_launch_spec(
            "/path with spaces/custom-ollama".to_owned(),
            Some(" Team/model:Tag "),
            Some("high"),
            "--verbose is prompt text\ncontinued",
            ["--fixture-flag", "fixture value"]
                .map(str::to_owned)
                .to_vec(),
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-ollama",
                "run",
                "Team/model:Tag",
                "--fixture-flag",
                "fixture value",
                "Prompt: --verbose is prompt text\ncontinued",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn terminal_launch_uses_default_model_and_omits_only_blank_prompts() {
        for (model, prompt, expected) in [
            (None, "", None),
            (Some(" --help "), " \t\n", None),
            (
                None,
                " keep this prompt\nverbatim ",
                Some(" keep this prompt\nverbatim "),
            ),
        ] {
            let spec = OllamaTerminalAdapter.build_launch_spec(
                "./custom-ollama".to_owned(),
                model,
                None,
                prompt,
                vec![],
                false,
            );
            assert_eq!(spec.argv[..3], ["./custom-ollama", "run", "llama3.2"]);
            assert_eq!(&spec.argv[3..], expected.as_slice());
            assert!(spec.env.is_empty());
        }
    }
}
