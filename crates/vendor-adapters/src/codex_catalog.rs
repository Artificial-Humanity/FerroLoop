//! Codex model catalog from the CLI's own `~/.codex/models_cache.json` (bytes in, values out).
//!
//! The file is one JSON object: `fetched_at` (RFC 3339), `etag`, `client_version`, `identity`
//! and `models`, an array of rows. Rows carry many fields; the parser reads only these:
//!
//! | Row field | [`ModelOption`] field |
//! |---|---|
//! | `slug` (trimmed) | `id` |
//! | `display_name` (trimmed; blank or missing is `None`) | `label` |
//! | `supported_reasoning_levels[].effort`, file order | `efforts` (labels `None`) |
//! | `default_reasoning_level`, if listed in `efforts` | `default_effort` |
//! | `context_window`, if positive | `context_window` |
//!
//! Rows are kept in file order (the order the Codex picker uses); FerroLoop pins no model to the
//! top. `effort_required` is `false`: Codex runs with its default effort. `selectable_windows` is
//! empty: the cache's `max_context_window` is not a choice the user makes at launch. Effort
//! `description` text is not used as a label; it is a sentence, not a name.
//!
//! **Visibility** matches the Hub (`codex_listed_models` in `crates/hub/src/discovery.rs`): only
//! rows whose `visibility` is exactly `"list"` are offered; `"hide"`, any other value, or no
//! value hides the row. Like the Hub, the slug is trimmed and a blank slug drops the row.
//!
//! **Id matching.** Slugs are trimmed before the duplicate check; the check is case-sensitive
//! (`GPT-x` and `gpt-x` are two models), and the first listed row wins.
//!
//! **Input size.** The parser holds the whole file and its parsed JSON in memory, and
//! [`ParseReport::skipped_rows`] grows with the input, so callers MUST cap the file size before
//! parsing (the Hub caps model files at 1 MiB, `MODEL_FILE_MAX_BYTES` in
//! `crates/hub/src/discovery.rs`). A synthetic 165 MB file of 1M rows peaked at 2.8 GB RSS.
//!
//! **No default model.** The cache has no default marker (its `priority` field only restates
//! the order), and Codex takes its default from `config.toml` or its own build, so no row is
//! `is_default`; the catalog contract then lets the vendor pick.
// Wired into the Catalog impls in the next commit; until then only the tests call this module.
#![cfg_attr(not(test), allow(dead_code))]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fl_core::vendor_adapter::{MAX_JSON_SAFE_INTEGER, ModelOption};
use serde_json::Value;

use crate::catalog_parse::{
    ModelList, ParseError, ParseReport, ParsedCatalog, SkipReason, SkippedRow, context_window,
    default_effort, efforts, label, parse_json, row_id,
};

/// Parse the bytes of a Codex `models_cache.json`. Fails only when the bytes are not JSON or the
/// top level is not an object with a `models` array; bad rows are left out and reported.
pub(crate) fn parse_codex_models_cache(bytes: &[u8]) -> Result<ParsedCatalog, ParseError> {
    let root = parse_json(bytes)?;
    let root = root
        .as_object()
        .ok_or(ParseError::WrongShape("the top level is not a JSON object"))?;
    let rows = root
        .get("models")
        .and_then(Value::as_array)
        .ok_or(ParseError::WrongShape(
            "`models` is missing or not an array",
        ))?;

    let mut report = ParseReport::default();
    let fetched_at = match root.get("fetched_at").filter(|v| !v.is_null()) {
        None => None,
        Some(value) => {
            let time = value.as_str().and_then(parse_fetched_at);
            report.invalid_fetched_at = time.is_none();
            time
        }
    };

    let mut list = ModelList::default();
    for (index, row) in rows.iter().enumerate() {
        let skip = |reason| SkippedRow {
            file: None,
            index,
            reason,
        };
        let Some(row) = row.as_object() else {
            report.skipped_rows.push(skip(SkipReason::NotAnObject));
            continue;
        };
        if row.get("visibility").and_then(Value::as_str) != Some("list") {
            report.hidden_rows += 1;
            continue;
        }
        let id = match row_id(row.get("slug")) {
            Ok(id) => id,
            Err(reason) => {
                report.skipped_rows.push(skip(reason));
                continue;
            }
        };
        if list.contains(&id) {
            report.skipped_rows.push(skip(SkipReason::DuplicateId(id)));
            continue;
        }
        let levels = row
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let efforts = efforts(levels.iter().map(effort_id), &mut report);
        let default_effort =
            default_effort(row.get("default_reasoning_level"), &efforts, &mut report);
        let model = ModelOption {
            id,
            label: label(row.get("display_name"), &mut report),
            is_default: false,
            efforts,
            default_effort,
            effort_required: false,
            context_window: context_window(row.get("context_window"), &mut report),
            selectable_windows: Vec::new(),
        };
        list.push(model, &mut report);
    }
    Ok(ParsedCatalog {
        models: list.finish(&mut report),
        fetched_at,
        report,
    })
}

/// A `supported_reasoning_levels` entry: `{"effort": "low", "description": …}`, or a bare
/// string.
fn effort_id(entry: &Value) -> Option<String> {
    entry
        .as_str()
        .or_else(|| entry.get("effort").and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

/// An RFC 3339 time within the range a `Provenance::observed_at` accepts.
fn parse_fetched_at(text: &str) -> Option<SystemTime> {
    let time = chrono::DateTime::parse_from_rfc3339(text.trim()).ok()?;
    let millis = u64::try_from(time.timestamp_millis()).ok()?;
    if millis > MAX_JSON_SAFE_INTEGER {
        return None;
    }
    let nanos = time.timestamp_subsec_nanos() % 1_000_000;
    UNIX_EPOCH.checked_add(Duration::from_millis(millis) + Duration::from_nanos(u64::from(nanos)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_parse::test_support::{assert_valid, efforts};
    use fl_core::vendor_adapter::{MAX_EFFORTS_PER_MODEL, MAX_LABEL_BYTES, MAX_MODELS};
    use serde_json::error::Category;
    use serde_json::json;

    const FIXTURE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/codex/models_cache.json"
    ));

    fn model(id: &str, label: Option<&str>) -> ModelOption {
        ModelOption {
            id: id.to_owned(),
            label: label.map(ToOwned::to_owned),
            is_default: false,
            efforts: Vec::new(),
            default_effort: None,
            effort_required: false,
            context_window: None,
            selectable_windows: Vec::new(),
        }
    }

    #[test]
    fn fixture_parses_to_the_listed_models_in_cache_order() {
        let parsed = parse_codex_models_cache(FIXTURE).unwrap();
        let all = ["low", "medium", "high", "xhigh", "max", "ultra"];
        let expected = vec![
            ModelOption {
                efforts: efforts(&all),
                default_effort: Some("low".into()),
                context_window: Some(500_000),
                ..model("gpt-9-sol", Some("GPT-9-Sol"))
            },
            ModelOption {
                // `default_reasoning_level` is `max`, which this model does not list.
                efforts: efforts(&["low", "medium", "high"]),
                context_window: Some(272_000),
                ..model("gpt-9-astra", None)
            },
            ModelOption {
                // A repeated `medium` and a blank effort are dropped; the window is 0.
                efforts: efforts(&["low", "medium", "high"]),
                default_effort: Some("medium".into()),
                ..model("gpt-8-luna", Some("GPT-8 Luna"))
            },
            ModelOption {
                // Bare-string levels are read too; the padded slug is trimmed.
                efforts: efforts(&["low", "high"]),
                default_effort: Some("high".into()),
                context_window: Some(128_000),
                ..model("gpt-8-terra", Some("GPT-8 Terra"))
            },
        ];
        assert_eq!(parsed.models, expected);
        assert_eq!(
            parsed.fetched_at,
            Some(
                UNIX_EPOCH
                    + Duration::from_millis(1_795_867_200_123)
                    + Duration::from_nanos(456_789)
            )
        );
        let report = &parsed.report;
        assert_eq!(
            report.hidden_rows, 2,
            "a `hide` row and a row with no visibility"
        );
        assert_eq!(
            report.skipped_rows,
            vec![
                SkippedRow {
                    file: None,
                    index: 3,
                    reason: SkipReason::DuplicateId("gpt-9-sol".into()),
                },
                SkippedRow {
                    file: None,
                    index: 4,
                    reason: SkipReason::MissingId,
                },
                SkippedRow {
                    file: None,
                    index: 6,
                    reason: SkipReason::NotAnObject,
                },
            ]
        );
        assert_eq!(report.skipped_efforts, 2);
        assert_eq!(report.unlisted_default_efforts, 1);
        assert_eq!(report.invalid_context_windows, 1);
        assert_eq!(report.extra_default_models, 0);
        assert_eq!(report.truncated_models, 0);
        assert!(!report.invalid_fetched_at);
        assert_valid(parsed.models, parsed.fetched_at);
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert_eq!(
            parse_codex_models_cache(b"{ \"models\": [ ").err(),
            Some(ParseError::InvalidJson(Category::Eof))
        );
        assert_eq!(
            parse_codex_models_cache(b"").err(),
            Some(ParseError::InvalidJson(Category::Eof))
        );
        // The error keeps serde's category, never the file content that serde's message quotes.
        let error = parse_codex_models_cache(b"{\"models\": [TOPSECRET-token-abc]}").unwrap_err();
        assert_eq!(error, ParseError::InvalidJson(Category::Syntax));
        assert_eq!(
            error.to_string(),
            "the file is not valid JSON (Syntax error)"
        );
    }

    #[test]
    fn wrong_top_level_shape_is_an_error() {
        for bytes in [
            &b"[]"[..],
            b"\"models\"",
            b"{}",
            b"{\"models\": {}}",
            b"{\"models\": null}",
        ] {
            assert!(
                matches!(
                    parse_codex_models_cache(bytes),
                    Err(ParseError::WrongShape(_))
                ),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[test]
    fn an_empty_model_list_is_an_empty_catalog() {
        let parsed = parse_codex_models_cache(br#"{"models": []}"#).unwrap();
        assert_eq!(parsed, ParsedCatalog::default());
    }

    #[test]
    fn bad_fetched_at_is_dropped_and_reported() {
        for fetched_at in [json!("yesterday"), json!(12), json!("1960-01-01T00:00:00Z")] {
            let bytes = json!({"fetched_at": fetched_at, "models": []}).to_string();
            let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
            assert_eq!(parsed.fetched_at, None, "{fetched_at}");
            assert!(parsed.report.invalid_fetched_at, "{fetched_at}");
        }
        let parsed = parse_codex_models_cache(br#"{"fetched_at": null, "models": []}"#).unwrap();
        assert!(!parsed.report.invalid_fetched_at);
    }

    #[test]
    fn over_limit_input_is_truncated_and_still_validates() {
        let long_label = "é".repeat(MAX_LABEL_BYTES); // 2 bytes per character
        let mut rows = vec![
            json!({"slug": "x".repeat(200), "visibility": "list"}),
            json!({
                "slug": "many-efforts",
                "visibility": "list",
                "display_name": long_label,
                "supported_reasoning_levels": (0..40).map(|i| json!({"effort": format!("e{i}")})).collect::<Vec<_>>(),
                "default_reasoning_level": "e39",
                "context_window": MAX_JSON_SAFE_INTEGER + 1,
            }),
        ];
        rows.extend((0..300).map(|i| json!({"slug": format!("m{i:03}"), "visibility": "list"})));
        let bytes = json!({"models": rows}).to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();

        assert_eq!(parsed.models.len(), MAX_MODELS);
        assert_eq!(parsed.models[0].id, "many-efforts");
        assert_eq!(parsed.models[1].id, "m000");
        assert_eq!(parsed.models[MAX_MODELS - 1].id, "m254");
        let first = &parsed.models[0];
        assert_eq!(first.efforts.len(), MAX_EFFORTS_PER_MODEL);
        assert_eq!(first.efforts[31].id, "e31");
        assert_eq!(first.default_effort, None, "e39 was cut");
        assert_eq!(first.context_window, None);
        assert_eq!(first.label.as_deref(), Some("é".repeat(128).as_str()));

        let report = &parsed.report;
        assert_eq!(
            report.skipped_rows,
            vec![SkippedRow {
                file: None,
                index: 0,
                reason: SkipReason::IdTooLong { len: 200 },
            }]
        );
        assert_eq!(report.truncated_models, 301 - MAX_MODELS);
        assert_eq!(report.skipped_efforts, 40 - MAX_EFFORTS_PER_MODEL);
        assert_eq!(report.unlisted_default_efforts, 1);
        assert_eq!(report.invalid_context_windows, 1);
        assert_eq!(report.truncated_labels, 1);
        assert_valid(parsed.models, None);
    }

    #[test]
    fn a_hidden_row_does_not_claim_its_slug() {
        let bytes = json!({"models": [
            {"slug": "a", "visibility": "hide", "display_name": "Hidden A"},
            {"slug": "a", "visibility": "list", "display_name": "Listed A"},
        ]})
        .to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
        assert_eq!(parsed.models, vec![model("a", Some("Listed A"))]);
        assert_eq!(parsed.report.hidden_rows, 1);
        assert!(parsed.report.skipped_rows.is_empty());
    }

    /// `validate()` refuses control characters, so a row whose slug has one is skipped, an
    /// effort with one is left out and a label with one is dropped; the rest still validates.
    #[test]
    fn control_characters_are_left_out() {
        let bytes = json!({"models": [
            {"slug": "gpt-\u{1b}[2J", "visibility": "list"},
            {"slug": "gpt-a", "visibility": "list", "display_name": "GPT\u{7}A",
             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "hi\u{0}gh"}],
             "default_reasoning_level": "hi\u{0}gh"},
        ]})
        .to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
        assert_eq!(
            parsed.models,
            vec![ModelOption {
                efforts: efforts(&["low"]),
                ..model("gpt-a", None)
            }]
        );
        assert_eq!(
            parsed.report.skipped_rows,
            vec![SkippedRow {
                file: None,
                index: 0,
                reason: SkipReason::ControlCharacter,
            }]
        );
        assert_eq!(parsed.report.control_character_labels, 1);
        assert_eq!(parsed.report.skipped_efforts, 1);
        assert_eq!(parsed.report.unlisted_default_efforts, 1);
        assert_valid(parsed.models, None);
    }
}
