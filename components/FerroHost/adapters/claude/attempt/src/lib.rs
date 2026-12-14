//! The Claude Code adapter.
//!
//! ⚠ Flags below were read from `claude --help` and `claude --version` on
//! **this machine**, version `2.1.273 (Claude Code)`, on 2026-09-20. Re-read
//! them before changing anything here: the flags are a property of the
//! installed binary, not of this file.
//!
//! Verified flags this adapter relies on (all present in the real `--help`
//! output, none carried over from memory):
//! - `prompt` — a positional argument: "Your prompt".
//! - `-p, --print` — "Print response and exit (useful for pipes)"; without
//!   it the CLI "starts an interactive session by default", which is not
//!   usable from a piped, non-tty child process.
//! - `--output-format json` — structured JSON output envelope containing
//!   `result`, `total_cost_usd`, and `usage` fields.
//! - `--max-budget-usd <amount>` — "Maximum dollar amount to spend on API
//!   calls (only works with --print)". This adapter derives it from
//!   `AttemptSpec::budget_usd_micros` and passes it through so the vendor
//!   binary enforces the same ceiling this adapter already refuses on at
//!   zero — defense in depth, not a substitute for the pre-flight check.

use ferrohost_contracts::attempt_output::parse_json_or_jsonl_envelope;
use ferrohost_contracts::{Adapter, AttemptDialect, AttemptInvocation, AttemptOutput};

#[derive(Debug, Default)]
pub struct ClaudeAttemptDialect;

impl Adapter for ClaudeAttemptDialect {
    fn vendor_id(&self) -> &'static str {
        "claude"
    }
}

impl AttemptDialect for ClaudeAttemptDialect {
    fn default_binary(&self) -> &'static str {
        "claude"
    }

    fn argv(&self, input: AttemptInvocation<'_>) -> Vec<String> {
        let budget_usd = input.budget_usd_micros as f64 / 1_000_000.0;
        vec![
            "-p".into(),
            input.instruction.to_owned(),
            "--output-format".into(),
            "json".into(),
            "--max-budget-usd".into(),
            format!("{budget_usd:.6}"),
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
        let dialect = ClaudeAttemptDialect;
        let prompt = "first line\nsecond line";
        let argv = dialect.argv(AttemptInvocation {
            project_root: Path::new("/fixture path"),
            instruction: prompt,
            budget_usd_micros: 1_100_001,
        });
        assert_eq!(dialect.vendor_id(), "claude");
        assert_eq!(dialect.default_binary(), "claude");
        assert_eq!(
            argv,
            [
                "-p",
                prompt,
                "--output-format",
                "json",
                "--max-budget-usd",
                "1.100001"
            ]
        );
    }
}
