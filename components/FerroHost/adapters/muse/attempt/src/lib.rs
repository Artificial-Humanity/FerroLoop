//! The Meta Muse CLI adapter.

use ferrohost_contracts::attempt_output::parse_json_or_jsonl_envelope;
use ferrohost_contracts::{Adapter, AttemptDialect, AttemptInvocation, AttemptOutput};

#[derive(Debug, Default)]
pub struct MuseAttemptDialect;

impl Adapter for MuseAttemptDialect {
    fn vendor_id(&self) -> &'static str {
        "muse"
    }
}

impl AttemptDialect for MuseAttemptDialect {
    fn default_binary(&self) -> &'static str {
        "muse"
    }

    fn argv(&self, input: AttemptInvocation<'_>) -> Vec<String> {
        vec!["exec".into(), "--json".into(), input.instruction.to_owned()]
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
        let dialect = MuseAttemptDialect;
        let prompt = "first line\nsecond line";
        let argv = dialect.argv(AttemptInvocation {
            project_root: Path::new("/fixture path"),
            instruction: prompt,
            budget_usd_micros: 1_100_001,
        });
        assert_eq!(dialect.vendor_id(), "muse");
        assert_eq!(dialect.default_binary(), "muse");
        assert_eq!(argv, ["exec", "--json", prompt]);
    }
}
