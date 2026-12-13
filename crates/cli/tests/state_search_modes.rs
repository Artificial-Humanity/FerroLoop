//! `fl state search --mode auto|lexical|vector|hybrid` and the `mode`
//! argument of the `fl_memory_search` MCP tool, end to end on throwaway
//! stores. The vector leg is the deterministic local hashing embedder: no
//! network and no model download.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;

use assert_cmd::Command;
use fl_core::ids::Kind;
use fl_core::state::{
    HOSTED_VERSION_STATE_SLUG_PREFIXES, MergeMode, RuntimeEntry, SensitivityPatch, StatePayload,
    StateScope, UpsertStateArgs,
};
use fl_core::store::{Handles, StateStore};
use fl_hub::lifecycle::HOSTED_RESPAWN_STATE_SLUG_PREFIX;
use fl_wire::hosted_recovery_notice::NOTICE_STATE_SLUG_PREFIX;
use serde_json::{Value, json};
use tempfile::TempDir;

/// `backend`: `None` is the default engine (FerroStore); `Some("redb")` forces redb.
fn fl(cfg: &TempDir, db: &Path, backend: Option<&str>) -> Command {
    let mut c = Command::cargo_bin("fl").unwrap();
    c.env("XDG_CONFIG_HOME", cfg.path())
        .env("XDG_DATA_HOME", cfg.path().join("data"))
        .env_remove("FL_DB")
        .env_remove("FL_STORE_BACKEND")
        .current_dir(cfg.path())
        .arg("--db")
        .arg(db);
    if let Some(b) = backend {
        c.env("FL_STORE_BACKEND", b);
    }
    c
}

fn set_memory(
    cfg: &TempDir,
    db: &Path,
    backend: Option<&str>,
    scope: &str,
    key: &str,
    s: &str,
    b: &str,
) {
    fl(cfg, db, backend)
        .args([
            "state",
            "memory",
            "set",
            "--scope",
            scope,
            "--key",
            key,
            "--category",
            "note",
            "--basis",
            "inference",
            "--summary",
            s,
            "--body",
            b,
            "--by",
            "test",
            "--json",
        ])
        .assert()
        .success();
}

/// The shared corpus. `build-cache` has the near word `checkpoint` only;
/// `exact-term` has the whole term `checkpointing`.
fn seed(cfg: &TempDir, db: &Path, backend: Option<&str>) {
    for (key, summary, body) in [
        (
            "build-cache",
            "checkpoint the build cache",
            "Nightly job writes a checkpoint of the build cache to disk.",
        ),
        (
            "exact-term",
            "quarterly planning",
            "checkpointing quarterly planning agenda",
        ),
        (
            "lunch-notes",
            "meeting notes about lunch",
            "The team agreed on sandwiches for the offsite.",
        ),
    ] {
        set_memory(cfg, db, backend, "workspace", key, summary, body);
    }
}

fn search(cfg: &TempDir, db: &Path, backend: Option<&str>, args: &[&str]) -> Value {
    let out = fl(cfg, db, backend)
        .args(["state", "search"])
        .args(args)
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

/// `(slug, score_millis)` of every hit, best first.
fn scored(v: &Value) -> Vec<(String, u64)> {
    v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["entry"]["slug"].as_str().unwrap().to_string(),
                h["score_millis"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn lit(items: &[(&str, u64)]) -> Vec<(String, u64)> {
    items.iter().map(|(s, m)| (s.to_string(), *m)).collect()
}

fn slugs(v: &Value) -> Vec<String> {
    v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry"]["slug"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn lexical_vector_and_hybrid_are_distinct_end_to_end() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    seed(&cfg, &db, None);
    let q = "checkpointing";

    let lex = search(&cfg, &db, None, &[q, "--mode", "lexical"]);
    assert_eq!(lex["mode"], "lexical", "{lex}");
    assert_eq!(slugs(&lex), ["exact-term"], "{lex}");
    assert!(lex["hits"][0]["score_millis"].as_u64().unwrap() > 0);

    let vec = search(&cfg, &db, None, &[q, "--mode", "vector"]);
    assert_eq!(vec["mode"], "vector", "{vec}");
    assert!(slugs(&vec).contains(&"build-cache".to_string()), "{vec}");
    assert!(vec["hits"][0]["score_millis"].as_u64().unwrap() > 0);
    assert_eq!(
        vec["total_hits"].as_u64().unwrap() as usize,
        slugs(&vec).len()
    );

    let hyb = search(&cfg, &db, None, &[q, "--mode", "hybrid"]);
    assert_eq!(hyb["mode"], "hybrid", "{hyb}");
    let hs = slugs(&hyb);
    assert_eq!(hs[0], "exact-term", "{hyb}");
    assert!(hs.contains(&"build-cache".to_string()), "{hyb}");
    assert!(
        hyb["hits"][0]["score_millis"].as_u64() > hyb["hits"][1]["score_millis"].as_u64(),
        "{hyb}"
    );
}

#[test]
fn every_mode_is_deterministic_across_runs_and_stores() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let (da, db_) = (a.path().join("s.redb"), b.path().join("s.redb"));
    seed(&a, &da, None);
    seed(&b, &db_, None);
    for mode in ["auto", "lexical", "vector", "hybrid"] {
        let one = search(&a, &da, None, &["checkpointing", "--mode", mode]);
        let again = search(&a, &da, None, &["checkpointing", "--mode", mode]);
        let other = search(&b, &db_, None, &["checkpointing", "--mode", mode]);
        assert!(!slugs(&one).is_empty(), "{mode}");
        assert_eq!(slugs(&one), slugs(&again), "{mode} repeat");
        assert_eq!(slugs(&one), slugs(&other), "{mode} across stores");
        let scores = |v: &Value| -> Vec<u64> {
            v["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["score_millis"].as_u64().unwrap())
                .collect()
        };
        assert_eq!(scores(&one), scores(&other), "{mode} scores");
    }
}

#[test]
fn scope_concern_and_limit_filters_apply_in_every_mode() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    set_memory(
        &cfg,
        &db,
        None,
        "workspace",
        "ws-cache",
        "checkpoint workspace cache",
        "x",
    );
    set_memory(
        &cfg,
        &db,
        None,
        "project:alpha",
        "proj-cache",
        "checkpoint project cache",
        "x",
    );
    set_memory(
        &cfg,
        &db,
        None,
        "project:alpha",
        "proj-cache-2",
        "checkpoint project cache two",
        "x",
    );
    for mode in ["auto", "lexical", "vector", "hybrid"] {
        let all = search(&cfg, &db, None, &["checkpoint cache", "--mode", mode]);
        assert_eq!(all["total_hits"], 3, "{mode}: {all}");

        let scoped = search(
            &cfg,
            &db,
            None,
            &[
                "checkpoint cache",
                "--mode",
                mode,
                "--scope",
                "project:alpha",
            ],
        );
        assert_eq!(scoped["total_hits"], 2, "{mode}: {scoped}");
        assert!(
            slugs(&scoped).iter().all(|s| s.starts_with("proj-cache")),
            "{mode}: {scoped}"
        );

        let limited = search(
            &cfg,
            &db,
            None,
            &["checkpoint cache", "--mode", mode, "--limit", "1"],
        );
        assert_eq!(limited["hits"].as_array().unwrap().len(), 1, "{mode}");
        assert_eq!(
            limited["total_hits"], 3,
            "{mode}: total is before the limit"
        );

        let wrong_concern = search(
            &cfg,
            &db,
            None,
            &["checkpoint cache", "--mode", mode, "--concern", "runtime"],
        );
        assert_eq!(wrong_concern["total_hits"], 0, "{mode}: {wrong_concern}");
    }
}

#[test]
fn writes_update_the_vector_leg_and_old_entries_are_backfilled() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    // Written before any vector search ever ran: backfilled by the first one.
    seed(&cfg, &db, None);
    let v = |cfg: &TempDir, db: &Path| {
        slugs(&search(
            cfg,
            db,
            None,
            &["checkpointing", "--mode", "vector"],
        ))
    };
    assert!(v(&cfg, &db).contains(&"build-cache".to_string()));

    // Create.
    set_memory(
        &cfg,
        &db,
        None,
        "workspace",
        "fresh",
        "checkpoint replay",
        "replaying one",
    );
    assert!(v(&cfg, &db).contains(&"fresh".to_string()));

    // Update: the same key now holds unrelated text.
    set_memory(
        &cfg,
        &db,
        None,
        "workspace",
        "build-cache",
        "lunch sandwiches",
        "offsite menu",
    );
    assert!(!v(&cfg, &db).contains(&"build-cache".to_string()));
    assert!(v(&cfg, &db).contains(&"fresh".to_string()));
}

#[test]
fn default_output_is_unchanged_golden() {
    let cfg = TempDir::new().unwrap();
    let ferro_db = cfg.path().join("f.redb");
    let redb_db = cfg.path().join("r.redb");
    seed(&cfg, &ferro_db, None);
    seed(&cfg, &redb_db, Some("redb"));

    // redb: BM25 only, exactly the original JSON shape (no `mode`, no `note`).
    let plain = search(&cfg, &redb_db, Some("redb"), &["checkpointing"]);
    let mut keys: Vec<&str> = plain
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["hits", "query", "total_hits"], "{plain}");
    assert_eq!(plain["query"], "checkpointing");
    assert_eq!(slugs(&plain), ["exact-term"]);
    // Literal scores captured from `rank_state_entries` (which `--mode auto`
    // delegates to unchanged) on this deterministic corpus.
    assert_eq!(scored(&plain), lit(&[("exact-term", 1124)]), "{plain}");
    let hit_keys: Vec<String> = {
        let mut k: Vec<String> = plain["hits"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        k.sort();
        k
    };
    assert_eq!(
        hit_keys,
        [
            "entry",
            "estimated_tokens",
            "matched_terms",
            "score_millis",
            "snippet"
        ]
    );
    // `--mode auto` is the default, byte for byte.
    assert_eq!(
        plain,
        search(
            &cfg,
            &redb_db,
            Some("redb"),
            &["checkpointing", "--mode", "auto"]
        )
    );

    // ferro: the fused ranking it always had, reported as `knowledge`.
    let fused = search(&cfg, &ferro_db, None, &["checkpointing"]);
    assert_eq!(fused["mode"], "knowledge", "{fused}");
    assert_eq!(
        scored(&fused),
        lit(&[("exact-term", 33), ("build-cache", 16)]),
        "{fused}"
    );
    assert_eq!(
        fused,
        search(&cfg, &ferro_db, None, &["checkpointing", "--mode", "auto"])
    );
    let hyb = search(
        &cfg,
        &ferro_db,
        None,
        &["checkpointing", "--mode", "hybrid"],
    );
    assert_eq!(slugs(&fused), slugs(&hyb));

    // Text output keeps its tab-separated line format.
    let out = fl(&cfg, &redb_db, Some("redb"))
        .args(["state", "search", "checkpointing"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    let cols: Vec<&str> = text.trim_end().split('\t').collect();
    assert_eq!(cols.len(), 6, "{text}");
    assert_eq!(&cols[1..4], ["workspace", "memory", "exact-term"], "{text}");
    assert!(cols[4].starts_with("tokens="), "{text}");
}

#[test]
fn vector_and_hybrid_are_refused_on_redb_and_lexical_still_works() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("r.redb");
    seed(&cfg, &db, Some("redb"));
    for mode in ["vector", "hybrid"] {
        let assert = fl(&cfg, &db, Some("redb"))
            .args(["state", "search", "checkpointing", "--mode", mode])
            .assert()
            .failure();
        let err = String::from_utf8_lossy(&assert.get_output().stderr).to_string();
        assert!(err.contains("needs the FerroStore engine"), "{mode}: {err}");
    }
    let lex = search(
        &cfg,
        &db,
        Some("redb"),
        &["checkpointing", "--mode", "lexical"],
    );
    assert_eq!(lex["mode"], "lexical");
    assert_eq!(slugs(&lex), ["exact-term"]);
}

#[test]
fn vector_and_hybrid_refuse_a_query_with_nothing_to_embed() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    seed(&cfg, &db, None);
    for mode in ["vector", "hybrid"] {
        let assert = fl(&cfg, &db, None)
            .args(["state", "search", "!!!", "--mode", mode])
            .assert()
            .failure();
        let err = String::from_utf8_lossy(&assert.get_output().stderr).to_string();
        assert!(err.contains("query has nothing to embed"), "{mode}: {err}");
    }
    // The default and lexical modes still answer an empty result.
    for mode in ["auto", "lexical"] {
        let v = search(&cfg, &db, None, &["!!!", "--mode", mode]);
        assert_eq!(v["total_hits"], 0, "{mode}: {v}");
    }
}

#[test]
fn an_unknown_mode_is_rejected_with_the_valid_values() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    let assert = fl(&cfg, &db, None)
        .args(["state", "search", "x", "--mode", "bm25"])
        .assert()
        .failure();
    let err = String::from_utf8_lossy(&assert.get_output().stderr).to_string();
    assert!(err.contains("auto, lexical, vector, hybrid"), "{err}");
}

#[test]
fn mcp_fl_memory_search_takes_a_mode_and_defaults_to_auto() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("s.redb");
    seed(&cfg, &db, None);

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_fl"));
    child
        .current_dir(cfg.path())
        .env("XDG_CONFIG_HOME", cfg.path())
        .env("XDG_DATA_HOME", cfg.path().join("data"))
        .env_remove("FL_DB")
        .env_remove("FL_STORE_BACKEND")
        .arg("--db")
        .arg(&db)
        .args(["state", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = child.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0;
    let mut call = |args: Value| -> Value {
        id += 1;
        let req = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "fl_memory_search", "arguments": args }
        });
        writeln!(input, "{req}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let payload = |resp: &Value| -> Value {
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    let lex = payload(&call(json!({"query": "checkpointing", "mode": "lexical"})));
    assert_eq!(lex["mode"], "lexical");
    assert_eq!(slugs(&lex), ["exact-term"]);
    let vec = payload(&call(json!({"query": "checkpointing", "mode": "vector"})));
    assert_eq!(vec["mode"], "vector");
    assert!(slugs(&vec).contains(&"build-cache".to_string()), "{vec}");
    let hyb = payload(&call(json!({"query": "checkpointing", "mode": "hybrid"})));
    assert_eq!(hyb["mode"], "hybrid");
    assert_eq!(slugs(&hyb)[0], "exact-term");
    let default = payload(&call(json!({"query": "checkpointing"})));
    assert_eq!(default["mode"], "knowledge", "default is auto: {default}");
    assert_eq!(slugs(&default), slugs(&hyb));

    let bad = call(json!({"query": "checkpointing", "mode": "bm25"}));
    assert_eq!(bad["result"]["isError"], true, "{bad}");

    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn internal_hosted_runtime_is_hidden_from_cli_and_mcp() {
    let cfg = TempDir::new().unwrap();
    let db = cfg.path().join("state.fls");
    let prefixes = || {
        [HOSTED_RESPAWN_STATE_SLUG_PREFIX, NOTICE_STATE_SLUG_PREFIX]
            .into_iter()
            .chain(HOSTED_VERSION_STATE_SLUG_PREFIXES)
    };
    let hidden_slugs = prefixes()
        .map(|prefix| format!("{prefix}fixture"))
        .collect::<Vec<_>>();
    let session_key = "hosted-session-codex-ada";
    let store = fl_store::open_store(&db).unwrap();
    let mut hidden = Vec::new();
    for key in hidden_slugs
        .iter()
        .map(String::as_str)
        .chain(["visible-runtime", session_key])
    {
        let entry = store
            .upsert_state(UpsertStateArgs {
                scope: StateScope::Workspace,
                slug: key.into(),
                sensitivity: if key == hidden_slugs[1].as_str() {
                    SensitivityPatch::SetSensitive
                } else {
                    SensitivityPatch::Inherit
                },
                payload: StatePayload::Runtime(RuntimeEntry {
                    value: if key == session_key {
                        json!("claimsentinel")
                    } else {
                        json!("fixture recovered terminal output")
                    },
                    merge_mode: MergeMode::Conflict,
                }),
                at: fl_core::at::At::from_unix_millis(0),
                by: "test".into(),
            })
            .unwrap();
        if key != "visible-runtime" && key != session_key {
            let handle = store
                .handle_of(Kind::State, entry.id.iri())
                .unwrap()
                .unwrap();
            hidden.push([key.to_owned(), entry.id.to_string(), handle.to_string()]);
        }
    }
    drop(store);

    let out = fl(&cfg, &db, None)
        .args(["state", "list", "--json"])
        .assert()
        .success();
    let list: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let mut visible: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["slug"].as_str().unwrap())
        .collect();
    visible.sort_unstable();
    assert_eq!(visible, [session_key, "visible-runtime"]);

    let mcp_call = |name: &str, arguments: Value| -> (bool, String) {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let out = fl(&cfg, &db, None)
            .args(["state", "mcp"])
            .write_stdin(format!("{request}\n"))
            .assert()
            .success();
        let response: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        let result = &response["result"];
        (
            result["isError"].as_bool().unwrap(),
            result["content"][0]["text"].as_str().unwrap().to_owned(),
        )
    };
    let (error, text) = mcp_call("state_list", json!({}));
    assert!(!error, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), list);

    let out = fl(&cfg, &db, None)
        .args(["state", "get", session_key, "--scope", "workspace"])
        .args(["--concern", "runtime", "--history", "--json"])
        .assert()
        .success();
    let history: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(
        history["entry"]["payload"]["runtime"]["value"],
        "claimsentinel"
    );
    let (error, text) = mcp_call(
        "state_get",
        json!({"id_or_key": session_key, "scope": "workspace", "concern": "runtime", "history": true}),
    );
    assert!(!error, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), history);
    let results = search(
        &cfg,
        &db,
        None,
        &[
            "claimsentinel",
            "--scope",
            "workspace",
            "--concern",
            "runtime",
        ],
    );
    assert_eq!(slugs(&results), [session_key], "{results}");

    fl(&cfg, &db, None)
        .args(["state", "resolve", session_key, "--scope", "workspace"])
        .args(["--concern", "runtime", "--by", "test", "--keep"])
        .arg(history["entry"]["head_revision"].as_str().unwrap())
        .assert()
        .code(1)
        .stderr(predicates::str::contains("reserved"));

    for identifiers in &hidden {
        for id in identifiers {
            fl(&cfg, &db, None)
                .args(["state", "get", id])
                .args(["--scope", "workspace", "--history", "--json"])
                .assert()
                .code(1)
                .stderr(predicates::str::contains("no state entry"));
            let (error, text) = mcp_call(
                "state_get",
                json!({
                    "id_or_key": id, "scope": "workspace", "concern": "runtime", "history": true,
                }),
            );
            assert!(error && text.contains("no state entry"), "{text}");
        }
    }
    let query = "recovered terminal output";
    for mode in ["auto", "lexical", "vector", "hybrid"] {
        let cli = search(&cfg, &db, None, &[query, "--mode", mode]);
        assert_eq!(slugs(&cli), ["visible-runtime"], "{cli}");
        assert_eq!(cli["total_hits"], 1, "{cli}");
        let (error, text) = mcp_call("fl_memory_search", json!({"query": query, "mode": mode}));
        assert!(!error, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), cli);
    }

    for key in prefixes()
        .map(|prefix| format!("{prefix}new").to_ascii_uppercase())
        .chain([session_key.to_ascii_uppercase()])
    {
        fl(&cfg, &db, None)
            .args(["state", "runtime", "set", "--scope", "workspace"])
            .args(["--key", &key])
            .args(["--value", "null", "--not-sensitive", "--by", "test"])
            .assert()
            .code(1)
            .stderr(predicates::str::contains("reserved"));
        let (error, text) = mcp_call(
            "state_set_runtime",
            json!({
                "scope": "workspace", "key": key,
                "value": null, "clear_sensitive": true, "by": "test",
            }),
        );
        assert!(error && text.contains("reserved"), "{text}");
    }

    let (error, text) = mcp_call(
        "state_set_runtime",
        json!({
            "scope": "project:demo", "key": session_key, "value": "ordinary project state", "by": "test",
        }),
    );
    assert!(!error, "{text}");
    let (error, text) = mcp_call(
        "state_get",
        json!({"scope": "project:demo", "id_or_key": session_key}),
    );
    assert!(!error && text.contains("ordinary project state"), "{text}");

    set_memory(
        &cfg,
        &db,
        None,
        "workspace",
        session_key,
        "ordinary workspace memory",
        "body",
    );
    let cli = fl(&cfg, &db, None)
        .args([
            "state",
            "render",
            "--scope",
            "workspace",
            "--include-sensitive",
        ])
        .assert()
        .success();
    let cli = std::str::from_utf8(&cli.get_output().stdout).unwrap();
    assert!(cli.contains("ordinary workspace memory"), "{cli}");
    assert!(!cli.contains("fixture recovered terminal output"), "{cli}");
    let (error, text) = mcp_call(
        "state_render",
        json!({"scope": "workspace", "include_sensitive": true}),
    );
    assert!(!error, "{text}");
    assert_eq!(text, cli);
}
