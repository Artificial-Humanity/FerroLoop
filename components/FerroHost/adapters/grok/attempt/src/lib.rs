//! The xAI Grok CLI adapter.

use ferrohost_contracts::attempt_output::parse_json_or_jsonl_envelope;
use ferrohost_contracts::{Adapter, AttemptDialect, AttemptInvocation, AttemptOutput};

#[derive(Debug, Default)]
pub struct GrokAttemptDialect;

impl Adapter for GrokAttemptDialect {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }
}

impl AttemptDialect for GrokAttemptDialect {
    fn default_binary(&self) -> &'static str {
        "grok"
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
        let dialect = GrokAttemptDialect;
        let prompt = "first line\nsecond line";
        let argv = dialect.argv(AttemptInvocation {
            project_root: Path::new("/fixture path"),
            instruction: prompt,
            budget_usd_micros: 1_100_001,
        });
        assert_eq!(dialect.vendor_id(), "grok");
        assert_eq!(dialect.default_binary(), "grok");
        assert_eq!(argv, ["-p", prompt, "--output-format", "json"]);
    }
}
