use ferrohost_contracts::{Adapter, HeadlessWireDialect};

/// Command syntax for Wire's Grok headless route.
#[derive(Debug)]
pub(crate) struct GrokHeadlessWireDialect;

impl Adapter for GrokHeadlessWireDialect {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }
}

impl HeadlessWireDialect for GrokHeadlessWireDialect {
    fn resume_argv(&self, native_id: &str, text: &str) -> Vec<String> {
        argv("-r", native_id, text)
    }

    fn retry_argv(&self, native_id: &str, text: &str, stderr: &str) -> Option<Vec<String>> {
        // Grok 1.0.70 emits a local session lookup failure and a remote restore failure.
        let said = stderr.to_ascii_lowercase();
        ((said.contains("session") && said.contains("not found"))
            || said.contains("failed to restore session"))
        .then(|| argv("-s", native_id, text))
    }
}

fn argv(session_flag: &str, native_id: &str, text: &str) -> Vec<String> {
    [
        "--no-auto-update",
        "--no-alt-screen",
        "--always-approve",
        session_flag,
        native_id,
        "-p",
        text,
    ]
    .map(str::to_owned)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_keeps_native_flags_in_order_and_text_in_one_argument() {
        let text = "--starts with a flag\nand has multiple lines";
        for (args, flag) in [
            (
                GrokHeadlessWireDialect.resume_argv("session-id", text),
                "-r",
            ),
            (
                GrokHeadlessWireDialect
                    .retry_argv("session-id", text, "Session not found")
                    .unwrap(),
                "-s",
            ),
        ] {
            assert_eq!(
                args,
                [
                    "--no-auto-update",
                    "--no-alt-screen",
                    "--always-approve",
                    flag,
                    "session-id",
                    "-p",
                    text,
                ],
            );
        }
    }

    #[test]
    fn resume_classifier_recognizes_missing_session_diagnostics() {
        for stderr in [
            r#"Session "session-id" not found locally"#,
            "error: SESSION NOT FOUND",
            "Failed to restore session from remote",
        ] {
            assert!(
                GrokHeadlessWireDialect
                    .retry_argv("session-id", "text", stderr)
                    .is_some(),
                "{stderr}"
            );
        }

        for stderr in [
            "",
            "tool error: file not found",
            "rate limited",
            "Error: Session ID session-id is already in use",
        ] {
            assert!(
                GrokHeadlessWireDialect
                    .retry_argv("session-id", "text", stderr)
                    .is_none(),
                "{stderr}"
            );
        }
    }
}
