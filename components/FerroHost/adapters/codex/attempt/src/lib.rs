//! The OpenAI Codex CLI adapter.
//!
//! Runs `codex exec --json --skip-git-repo-check -C <project_root> <instruction>`
//! and parses its JSONL event stream (`item.completed` and `turn.completed`).

use ferrohost_contracts::attempt_output::parse_json_or_jsonl_envelope;
use ferrohost_contracts::{Adapter, AttemptDialect, AttemptInvocation, AttemptOutput};

#[derive(Debug, Default)]
pub struct CodexAttemptDialect;

impl Adapter for CodexAttemptDialect {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }
}

impl AttemptDialect for CodexAttemptDialect {
    fn default_binary(&self) -> &'static str {
        "codex"
    }

    fn argv(&self, input: AttemptInvocation<'_>) -> Vec<String> {
        vec![
            "exec".into(),
            "--json".into(),
            "--skip-git-repo-check".into(),
            "-C".into(),
            input.project_root.to_string_lossy().into_owned(),
            input.instruction.to_owned(),
        ]
    }

    fn parse_output(&self, stdout: &[u8], stderr: &[u8]) -> AttemptOutput {
        parse_json_or_jsonl_envelope(stdout, stderr, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn native_attempt_keeps_binary_and_exact_argument_boundaries() {
        let dialect = CodexAttemptDialect;
        let prompt = "first line\nsecond line";
        let argv = dialect.argv(AttemptInvocation {
            project_root: Path::new("/fixture path"),
            instruction: prompt,
            budget_usd_micros: 1_100_001,
        });
        assert_eq!(dialect.vendor_id(), "codex");
        assert_eq!(dialect.default_binary(), "codex");
        assert_eq!(
            argv,
            [
                "exec",
                "--json",
                "--skip-git-repo-check",
                "-C",
                "/fixture path",
                prompt
            ]
        );
    }
}
