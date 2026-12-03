//! Compatibility runner and dialect for standalone Antigravity CLI attempts.

super::built_in::builtin_runner!(
    AntigravityAdapter,
    AntigravityDialect,
    Antigravity,
    ferrohost_antigravity_attempt::AntigravityAttemptDialect
);

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::ids::{RecordId, seq_iri};
    use fl_core::log::AttemptStatus;

    fn spec(root: &std::path::Path, timeout: u64) -> AttemptSpec {
        AttemptSpec {
            project_root: root.to_path_buf(),
            record: RecordId(seq_iri(1)),
            instruction: "say hello".into(),
            timeout_secs: timeout,
            budget_usd_micros: 1_000_000,
        }
    }

    #[test]
    fn public_dialect_keeps_its_runner_identity() {
        assert_eq!(AntigravityDialect.kind(), AdapterKind::Antigravity);
        assert_eq!(AntigravityDialect.default_binary(), "agy");
        assert_eq!(AntigravityAdapter::new("agy".into()).id(), "antigravity");
    }

    #[tokio::test]
    async fn parses_json_output_and_applies_rate_card_fallback() {
        let d = tempfile::tempdir().unwrap();
        let stub = d.path().join("agy-json.sh");
        let payload =
            r#"{"response":"agy finished","usage":{"input_tokens":2000,"output_tokens":500}}"#;
        let script = format!("#!/bin/sh\nprintf '%s\\n' '{payload}'\n");
        std::fs::write(&stub, script).unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let a = AntigravityAdapter::new(stub.to_string_lossy().into_owned()).with_rate_card(Some(
            RateCard {
                input_usd_micros_per_mtok: 1_250_000,
                output_usd_micros_per_mtok: 5_000_000,
            },
        ));
        let out = a.attempt(spec(d.path(), 5)).await.unwrap();
        assert_eq!(out.status, AttemptStatus::Completed);
        assert_eq!(out.output_excerpt, "agy finished");
        assert_eq!(out.tokens_in, 2000);
        assert_eq!(out.tokens_out, 500);
        // 2000 * 1.25 + 500 * 5 = 2500 + 2500 = 5000 micro-USD
        assert_eq!(out.cost_usd_micros, 5000);
    }

    #[tokio::test]
    async fn zero_budget_is_refused_before_spawn() {
        let d = tempfile::tempdir().unwrap();
        let a = AntigravityAdapter::new("agy".into());
        let mut s = spec(d.path(), 30);
        s.budget_usd_micros = 0;
        let out = a.attempt(s).await.unwrap();
        assert_eq!(out.status, AttemptStatus::Refused);
        assert_eq!(out.duration_ms, 0);
    }

    #[tokio::test]
    async fn missing_binary_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let a = AntigravityAdapter::new("missing-agy-binary-999".into());
        let out = a.attempt(spec(d.path(), 5)).await.unwrap();
        assert_eq!(out.status, AttemptStatus::Refused);
        assert!(out.output_excerpt.contains("missing-agy-binary-999"));
    }
}
