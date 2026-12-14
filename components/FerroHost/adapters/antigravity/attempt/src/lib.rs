//! The Google Antigravity (`agy`) CLI adapter.

use ferrohost_contracts::attempt_output::parse_json_or_jsonl_envelope;
use ferrohost_contracts::{Adapter, AttemptDialect, AttemptInvocation, AttemptOutput};

#[derive(Debug, Default)]
pub struct AntigravityAttemptDialect;

impl Adapter for AntigravityAttemptDialect {
    fn vendor_id(&self) -> &'static str {
        "antigravity"
    }
}

impl AttemptDialect for AntigravityAttemptDialect {
    fn default_binary(&self) -> &'static str {
        "agy"
    }

    fn argv(&self, input: AttemptInvocation<'_>) -> Vec<String> {
        vec![
            "-p".into(),
            input.instruction.to_owned(),
            "--output-format".into(),
            "json".into(),
        ]
    }

    fn parse_output(&self, stdout: &[u8], stderr: &[u8]) -> AttemptOutput {
        parse_json_or_jsonl_envelope(stdout, stderr, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn native_attempt_keeps_binary_and_exact_argument_boundaries() {
        let dialect = AntigravityAttemptDialect;
        let prompt = "first line\nsecond line";
        let argv = dialect.argv(AttemptInvocation {
            project_root: Path::new("/fixture path"),
            instruction: prompt,
            budget_usd_micros: 1_100_001,
        });
        assert_eq!(dialect.vendor_id(), "antigravity");
        assert_eq!(dialect.default_binary(), "agy");
        assert_eq!(argv, ["-p", prompt, "--output-format", "json"]);
    }
}
