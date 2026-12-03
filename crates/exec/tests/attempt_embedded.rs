//! The public Exec runners work in a process with no CLI composition.
#![cfg(unix)]

use fl_core::ids::{RecordId, seq_iri};
use fl_core::log::AttemptStatus;
use fl_exec::adapters::{
    AdapterBuild, AntigravityAdapter, AnyAdapter, ClaudeAdapter, CodexAdapter, GrokAdapter,
    MuseAdapter,
};
use fl_exec::runner::{AttemptOutcome, AttemptSpec, Runner};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

async fn verify_attempt(runner: impl Runner, expected: &str, project: &Path) {
    assert_eq!(runner.id(), expected);
    let AttemptOutcome {
        status,
        output_excerpt,
        tokens_in,
        tokens_out,
        cost_usd_micros,
        ..
    } = runner
        .attempt(AttemptSpec {
            project_root: project.to_path_buf(),
            record: RecordId(seq_iri(1)),
            instruction: "literal instruction".into(),
            timeout_secs: 5,
            budget_usd_micros: 100,
        })
        .await
        .unwrap();
    assert_eq!(status, AttemptStatus::Completed, "{output_excerpt}");
    assert_eq!(output_excerpt, "fixture reply");
    assert_eq!((tokens_in, tokens_out, cost_usd_micros), (17, 5, 34));
}

#[tokio::test]
async fn typed_and_dynamic_attempts_run_without_installing_a_registry() {
    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("standalone-vendor");
    fs::write(
        &executable,
        r#"#!/bin/sh
case "$*" in
    *'literal instruction'*) ;;
    *) exit 9 ;;
esac
printf '%s\n' '{"result":"fixture reply","usage":{"input_tokens":17,"output_tokens":5},"cost_usd_micros":34}'
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    let binary = executable.to_str().unwrap();
    let project = fixture.path();

    verify_attempt(
        AntigravityAdapter::new(binary.into()),
        "antigravity",
        project,
    )
    .await;
    verify_attempt(ClaudeAdapter::new(binary.into()), "claude", project).await;
    verify_attempt(CodexAdapter::new(binary.into()), "codex", project).await;
    verify_attempt(GrokAdapter::new(binary.into()), "grok", project).await;
    verify_attempt(MuseAdapter::new(binary.into()), "muse", project).await;

    for vendor in ["antigravity", "claude", "codex", "grok", "muse"] {
        let runner = AnyAdapter::from_vendor_id(
            vendor,
            AdapterBuild {
                binary_override: Some(binary.into()),
                ..AdapterBuild::default()
            },
        )
        .unwrap();
        verify_attempt(runner, vendor, project).await;
    }
}
