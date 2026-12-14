//! End-to-end behaviour of the standalone surface, on a real `RedbStore`.

use std::process::Command;

use fl_state::code_index::{
    CodeSearchKind, load_token_gain, record_token_gain_index, record_token_gain_query,
    search_code_index,
};
use fl_state::ferrostate::create_state_checkpoint;
use fl_state::recall::{effective_search_limit, search_store};
use fl_state::redact::{REDACTED, redact_sensitive_entry, redact_sensitive_hit};
use fl_state::state::{
    HandoffEntry, MemoryBasis, MemoryCategory, MemoryEntry, MemoryLifecycle, SensitivityPatch,
    StateConcern, StateEntry, StatePayload, StateScope, UpsertStateArgs,
};
use fl_state::{At, RedbStore, StateStore};
use tempfile::TempDir;

fn at(ms: u64) -> At {
    At::from_unix_millis(ms)
}

fn memory(summary: &str, body: &str) -> StatePayload {
    StatePayload::Memory(MemoryEntry {
        category: MemoryCategory::Note,
        basis: MemoryBasis::Measured,
        lifecycle: MemoryLifecycle::Active,
        superseded_by: None,
        pinned: false,
        summary: summary.into(),
        body: body.into(),
    })
}

fn put(
    store: &RedbStore,
    scope: StateScope,
    slug: &str,
    sensitivity: SensitivityPatch,
    payload: StatePayload,
    ms: u64,
) -> StateEntry {
    store
        .upsert_state(UpsertStateArgs {
            scope,
            slug: slug.into(),
            sensitivity,
            payload,
            at: at(ms),
            by: "test-agent".into(),
        })
        .expect("upsert")
}

fn open() -> (TempDir, RedbStore) {
    let tmp = TempDir::new().unwrap();
    let store = RedbStore::open(&tmp.path().join("state.redb")).unwrap();
    (tmp, store)
}

#[test]
fn scopes_keep_entries_apart_and_a_rewrite_keeps_one_entry_with_history() {
    let (_tmp, store) = open();
    let scopes = [
        StateScope::Workspace,
        StateScope::Project("alpha".into()),
        StateScope::Agent("worker".into()),
        StateScope::Workflow("run-1".into()),
    ];
    for (i, scope) in scopes.iter().enumerate() {
        put(
            &store,
            scope.clone(),
            "note",
            SensitivityPatch::Inherit,
            memory("a note", "body"),
            100 + i as u64,
        );
    }
    assert_eq!(store.list_state(None, None).unwrap().len(), 4);
    let project_only = store
        .list_state(Some(&StateScope::Project("alpha".into())), None)
        .unwrap();
    assert_eq!(project_only.len(), 1);

    let first = project_only[0].clone();
    let second = put(
        &store,
        StateScope::Project("alpha".into()),
        "note",
        SensitivityPatch::Inherit,
        memory("a note", "body, rewritten"),
        500,
    );
    assert_eq!(first.id, second.id, "same key keeps one entry");
    assert_ne!(first.head_revision, second.head_revision);
    assert_eq!(store.state_revisions(&first.id).unwrap().len(), 2);
}

#[test]
fn search_ranks_by_relevance_and_reports_the_total_before_the_cut() {
    let (_tmp, store) = open();
    let scope = StateScope::Project("alpha".into());
    put(
        &store,
        scope.clone(),
        "tokenizer",
        SensitivityPatch::Inherit,
        memory("the tokenizer", "tokenizer tokenizer splits text"),
        100,
    );
    put(
        &store,
        scope.clone(),
        "unrelated",
        SensitivityPatch::Inherit,
        memory("something else", "mentions tokenizer once"),
        101,
    );
    put(
        &store,
        scope.clone(),
        "other",
        SensitivityPatch::Inherit,
        memory("nothing", "nothing relevant"),
        102,
    );

    let (hits, total) = search_store(&store, "tokenizer", None, None, Some(1)).unwrap();
    assert_eq!(total, 2, "two entries match; the third does not");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.slug, "tokenizer", "slug match ranks first");
    assert!(hits[0].estimated_tokens > 0);

    let (none, zero) = search_store(&store, "", None, None, None).unwrap();
    assert!(none.is_empty() && zero == 0);
}

#[test]
fn search_limit_defaults_and_is_capped() {
    assert_eq!(effective_search_limit(None), 10);
    assert_eq!(effective_search_limit(Some(3)), 3);
    assert_eq!(effective_search_limit(Some(10_000)), 100);
}

#[test]
fn redaction_hides_sensitive_content_and_leaves_other_entries_alone() {
    let (_tmp, store) = open();
    let scope = StateScope::Workspace;
    let secret = put(
        &store,
        scope.clone(),
        "vault-note",
        SensitivityPatch::SetSensitive,
        memory("hidden summary", "launch code swordfish"),
        100,
    );
    let open_entry = put(
        &store,
        scope.clone(),
        "plain-note",
        SensitivityPatch::Inherit,
        memory("public summary", "swordfish is a fish"),
        101,
    );

    let redacted = redact_sensitive_entry(secret.clone());
    assert_eq!(redacted.id, secret.id, "identity survives redaction");
    match redacted.payload {
        StatePayload::Memory(m) => {
            assert_eq!((m.summary.as_str(), m.body.as_str()), (REDACTED, REDACTED));
        }
        other => panic!("payload changed kind: {other:?}"),
    }
    assert_eq!(redact_sensitive_entry(open_entry.clone()), open_entry);

    let (hits, _) = search_store(&store, "swordfish", None, None, None).unwrap();
    assert_eq!(hits.len(), 2);
    for hit in hits {
        let sensitive = hit.entry.sensitive;
        let hit = redact_sensitive_hit(hit);
        if sensitive {
            assert_eq!(hit.snippet, REDACTED);
        } else {
            assert_ne!(hit.snippet, REDACTED);
        }
    }
}

#[test]
fn redacting_a_sensitive_handoff_empties_its_lists() {
    let (_tmp, store) = open();
    let entry = put(
        &store,
        StateScope::Agent("worker".into()),
        "handoff",
        SensitivityPatch::SetSensitive,
        StatePayload::Handoff(HandoffEntry {
            summary: "where things stand".into(),
            shipped: vec!["a".into()],
            in_flight: vec!["b".into()],
            blockers: vec!["c".into()],
            next_steps: vec!["d".into()],
            notes: Some("private".into()),
        }),
        100,
    );
    assert_eq!(entry.concern, StateConcern::Handoff);
    let StatePayload::Handoff(h) = redact_sensitive_entry(entry).payload else {
        panic!("not a handoff");
    };
    assert_eq!(h.summary, REDACTED);
    assert_eq!(h.notes.as_deref(), Some(REDACTED));
    assert!(h.shipped.is_empty() && h.in_flight.is_empty());
    assert!(h.blockers.is_empty() && h.next_steps.is_empty());
}

#[test]
fn clearing_sensitivity_keeps_ever_sensitive() {
    let (_tmp, store) = open();
    let scope = StateScope::Workspace;
    let marked = put(
        &store,
        scope.clone(),
        "n",
        SensitivityPatch::SetSensitive,
        memory("s", "b"),
        100,
    );
    assert!(marked.sensitive && marked.ever_sensitive);
    let cleared = put(
        &store,
        scope,
        "n",
        SensitivityPatch::ClearSensitive,
        memory("s", "b"),
        200,
    );
    assert!(!cleared.sensitive && cleared.ever_sensitive);
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test-agent",
            "-c",
            "user.email=test-agent@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn a_checkpoint_records_branch_head_and_dirty_files_as_a_handoff() {
    let (tmp, store) = open();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "work"]);
    std::fs::write(repo.join("a.txt"), "one").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "first commit"]);
    std::fs::write(repo.join("b.txt"), "two").unwrap();

    let report = create_state_checkpoint(
        &store,
        &repo,
        StateScope::Agent("worker".into()),
        Some("session-end"),
        None,
        "test-agent",
        at(1_000),
    )
    .expect("checkpoint");
    assert_eq!(report.branch, "work");
    assert_eq!(report.dirty_files, 1);
    assert_eq!(report.head_sha.len(), 40);
    assert_eq!(report.entry.concern, StateConcern::Handoff);

    let stored = store
        .get_state_by_key(
            &StateScope::Agent("worker".into()),
            StateConcern::Handoff,
            "session-end",
        )
        .unwrap()
        .expect("stored by key");
    assert_eq!(stored.id, report.entry.id);
}

#[test]
fn a_checkpoint_of_a_directory_that_is_not_a_repository_is_refused() {
    let (tmp, store) = open();
    let plain = tmp.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let result = create_state_checkpoint(
        &store,
        &plain,
        StateScope::Workspace,
        Some("nope"),
        None,
        "test-agent",
        at(1),
    );
    assert!(result.is_err());
    assert!(store.list_state(None, None).unwrap().is_empty());
}

#[test]
fn the_code_index_finds_definitions_and_the_ledger_accumulates() {
    let (tmp, store) = open();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let mut text = String::from("pub fn target_function(a: u32) -> u32 {\n    a + 1\n}\n");
    for i in 0..60 {
        text.push_str(&format!("fn filler_{i}() {{\n    let _ = {i};\n}}\n"));
    }
    std::fs::write(src.join("lib.rs"), &text).unwrap();

    let found = search_code_index(&src, CodeSearchKind::Def, "target_function", 10);
    assert_eq!(found.symbols.len(), 1);
    let hit = &found.symbols[0];
    assert_eq!(hit.name, "target_function");
    assert_eq!(hit.path, "lib.rs");
    assert!(
        found.tokens_saved_this_query > 0,
        "a snippet of one function costs less than the whole file"
    );
    assert!(found.symbols_indexed >= 61);

    assert_eq!(load_token_gain(&store).queries_count, 0);
    record_token_gain_index(
        &store,
        found.files_indexed,
        found.symbols_indexed,
        at(1),
        "t",
    )
    .unwrap();
    for ms in [2, 3] {
        record_token_gain_query(
            &store,
            found.tokens_saved_this_query,
            None,
            found.files_indexed,
            found.symbols_indexed,
            at(ms),
            "t",
        )
        .unwrap();
    }
    let gain = load_token_gain(&store);
    assert_eq!(gain.queries_count, 2);
    assert_eq!(gain.tokens_saved, 2 * found.tokens_saved_this_query);
}

#[test]
fn a_missing_code_root_yields_an_empty_index() {
    let tmp = TempDir::new().unwrap();
    let out = search_code_index(&tmp.path().join("absent"), CodeSearchKind::Search, "x", 5);
    assert!(out.symbols.is_empty());
    assert_eq!(out.files_indexed, 0);
}
