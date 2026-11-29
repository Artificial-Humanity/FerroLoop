//! Shared pieces of the vendor cache-file parsers ([`crate::codex_catalog`] and
//! [`crate::muse_catalog`]).
//!
//! The parsers take bytes and return values: they read no files and no clock. They never fail on
//! a bad row. A row that cannot become a valid [`ModelOption`] is left out and counted in
//! [`ParseReport`], so one odd row does not hide the rest of the cache. Only a file that is not
//! JSON, or whose top level has the wrong shape, is a [`ParseError`].
//!
//! **Input size.** The parsers keep no size limit of their own: they hold the whole input and
//! its parsed JSON in memory, and [`ParseReport::skipped_rows`] grows with the input. Callers
//! MUST cap the input size before parsing (the Hub caps model files at 1 MiB,
//! `MODEL_FILE_MAX_BYTES` in `crates/hub/src/discovery.rs`). A synthetic 165 MB file of 1M rows
//! peaked at 2.8 GB RSS.
//!
//! **Ids.** [`row_id`] trims ids, and [`ModelList`] compares the trimmed ids case-sensitively.
//!
//! Every list a parser returns passes [`fl_core::vendor_adapter::VendorCatalog::validate`]:
//! ids are trimmed, nonempty, unique and at most [`MAX_ID_BYTES`] long, labels are cut to
//! [`MAX_LABEL_BYTES`], efforts are capped at [`MAX_EFFORTS_PER_MODEL`] and models at
//! [`MAX_MODELS`] (the first ones in display order are kept), context windows are positive and at
//! most [`MAX_JSON_SAFE_INTEGER`], selectable windows are capped at [`MAX_SELECTABLE_WINDOWS`], at
//! most one model is the default, and a default effort is one of the listed efforts.
//!
//! **Control characters** ([`char::is_control`]) are refused by `validate()` in ids and labels.
//! A row whose trimmed id has one is skipped ([`SkipReason::ControlCharacter`]), an effort id with
//! one is skipped like any unusable effort, and a label with one is dropped (the model stays and
//! FerroDeck shows its id), counted in [`ParseReport::control_character_labels`].

use std::collections::BTreeSet;
use std::time::SystemTime;

use fl_core::vendor_adapter::{
    EffortOption, MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_LABEL_BYTES,
    MAX_MODELS, MAX_SELECTABLE_WINDOWS, ModelOption,
};
use serde_json::Value;
use serde_json::error::Category;

/// The models a vendor cache file offers, in display order, and what the parser left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ParsedCatalog {
    pub(crate) models: Vec<ModelOption>,
    /// When the vendor wrote the list, if the file says so. Always at or after the Unix epoch and
    /// at most [`MAX_JSON_SAFE_INTEGER`] milliseconds after it, so it is a valid
    /// `Provenance::observed_at`.
    pub(crate) fetched_at: Option<SystemTime>,
    pub(crate) report: ParseReport,
}

/// What a parser left out or changed. All zero or empty for a clean file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ParseReport {
    /// Rows left out on purpose: the vendor marks them hidden, or an owner rule hides them.
    pub(crate) hidden_rows: usize,
    /// Rows left out because they cannot form a valid model.
    pub(crate) skipped_rows: Vec<SkippedRow>,
    /// Files left out because they are not JSON or have the wrong shape (Muse only).
    pub(crate) skipped_files: Vec<SkippedFile>,
    /// JSON entries the cache reader left out unread before parsing (Muse only): a directory
    /// named `*.json`, a file past the 1 MiB cap, a file past the 4 MiB budget, or an entry
    /// past the 64-file cap. The log line counts them as skipped files.
    pub(crate) unread_files: usize,
    /// JSON entries the cache reader refused before parsing (Muse only): a symbolic link, a
    /// FIFO, a device or a socket. Nothing was read from them.
    pub(crate) refused_files: usize,
    /// Effort entries left out: no usable id, a repeat, or past [`MAX_EFFORTS_PER_MODEL`].
    /// Efforts withheld by an owner rule (Muse `none` and `ultra`) are not counted.
    pub(crate) skipped_efforts: usize,
    /// Default efforts dropped because the model does not list them.
    pub(crate) unlisted_default_efforts: usize,
    /// Context windows dropped because they are not a positive integer within
    /// [`MAX_JSON_SAFE_INTEGER`]. A missing or `null` window is not counted.
    pub(crate) invalid_context_windows: usize,
    /// Default-model flags dropped because an earlier model already has one. An adapter that
    /// replaces every cache default flag with its own default (Muse) sets this to zero: no
    /// cache flag is used there, so a second one is not a fault.
    pub(crate) extra_default_models: usize,
    /// Labels cut to [`MAX_LABEL_BYTES`].
    pub(crate) truncated_labels: usize,
    /// Labels dropped because they contain a control character.
    pub(crate) control_character_labels: usize,
    /// Selectable context windows dropped past [`MAX_SELECTABLE_WINDOWS`].
    pub(crate) truncated_windows: usize,
    /// Valid models dropped past [`MAX_MODELS`].
    pub(crate) truncated_models: usize,
    /// The file has a `fetched_at` that is not an RFC 3339 time within the provenance range.
    pub(crate) invalid_fetched_at: bool,
    /// Sources asked live that gave no usable answer while another source answered (the
    /// `local` vendor's engines): they timed out, broke the connection, gave an unusable answer
    /// or have an unusable address setting. An engine that is not running is not counted.
    pub(crate) failed_engines: usize,
}

/// A row that the parser left out, by its position in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedRow {
    /// The file name, for parsers that read several files.
    pub(crate) file: Option<String>,
    /// The zero-based index of the row in its file's model list.
    pub(crate) index: usize,
    pub(crate) reason: SkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SkipReason {
    NotAnObject,
    /// The id field is missing, not a string, or blank.
    MissingId,
    /// The trimmed id is longer than [`MAX_ID_BYTES`].
    IdTooLong {
        len: usize,
    },
    /// The trimmed id contains a control character ([`char::is_control`]).
    ControlCharacter,
    /// An earlier row already lists this id; the first row wins.
    DuplicateId(String),
}

/// A file that the parser left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedFile {
    pub(crate) name: String,
    pub(crate) error: ParseError,
}

/// The whole input is unusable. Fixed text: never file content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ParseError {
    /// Only serde's error category is kept (`Syntax`, `Eof`, ...): its message can quote file
    /// content.
    #[error("the file is not valid JSON ({0:?} error)")]
    InvalidJson(Category),
    #[error("the file has the wrong shape: {0}")]
    WrongShape(&'static str),
}

/// Parse `bytes` as JSON.
pub(crate) fn parse_json(bytes: &[u8]) -> Result<Value, ParseError> {
    serde_json::from_slice(bytes).map_err(|e| ParseError::InvalidJson(e.classify()))
}

/// A row's model id: the trimmed string, if nonempty, at most [`MAX_ID_BYTES`] long and free of
/// control characters.
pub(crate) fn row_id(value: Option<&Value>) -> Result<String, SkipReason> {
    trimmed_id(value.and_then(Value::as_str))
}

/// [`row_id`] for an id that is not a JSON value, such as an object key.
pub(crate) fn trimmed_id(text: Option<&str>) -> Result<String, SkipReason> {
    let id = text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(SkipReason::MissingId)?;
    if id.len() > MAX_ID_BYTES {
        return Err(SkipReason::IdTooLong { len: id.len() });
    }
    if has_control(id) {
        return Err(SkipReason::ControlCharacter);
    }
    Ok(id.to_owned())
}

/// Whether `text` contains a control character, which `validate()` refuses in ids and labels.
fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// A trimmed, nonempty string label, cut to [`MAX_LABEL_BYTES`] on a character boundary. A
/// label with a control character is dropped and counted.
pub(crate) fn label(value: Option<&Value>, report: &mut ParseReport) -> Option<String> {
    let text = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if has_control(text) {
        report.control_character_labels += 1;
        return None;
    }
    if text.len() <= MAX_LABEL_BYTES {
        return Some(text.to_owned());
    }
    report.truncated_labels += 1;
    let mut end = MAX_LABEL_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(text[..end].trim_end().to_owned())
}

/// A positive context window within [`MAX_JSON_SAFE_INTEGER`]. Anything else but a missing or
/// `null` value is counted in [`ParseReport::invalid_context_windows`].
pub(crate) fn context_window(value: Option<&Value>, report: &mut ParseReport) -> Option<u64> {
    let value = value.filter(|v| !v.is_null())?;
    let window = value
        .as_u64()
        .filter(|&n| n > 0 && n <= MAX_JSON_SAFE_INTEGER);
    if window.is_none() {
        report.invalid_context_windows += 1;
    }
    window
}

/// The selectable context windows: each valid candidate (see [`context_window`]) and `default`,
/// ascending and without repeats, cut to [`MAX_SELECTABLE_WINDOWS`]. The cut keeps `default` (so
/// the model's window stays selectable) and the smallest of the others, and is counted in
/// [`ParseReport::truncated_windows`].
pub(crate) fn selectable_windows<'a>(
    default: Option<u64>,
    candidates: impl IntoIterator<Item = &'a Value>,
    report: &mut ParseReport,
) -> Vec<u64> {
    let mut others: Vec<u64> = candidates
        .into_iter()
        .filter_map(|value| context_window(Some(value), report))
        .filter(|&window| Some(window) != default)
        .collect();
    others.sort_unstable();
    others.dedup();
    let room = MAX_SELECTABLE_WINDOWS - usize::from(default.is_some());
    if others.len() > room {
        report.truncated_windows += others.len() - room;
        others.truncate(room);
    }
    others.extend(default);
    others.sort_unstable();
    others
}

/// Build an effort list from candidate ids in display order. Each id is trimmed; blank ids, ids
/// longer than [`MAX_ID_BYTES`] or with a control character, repeats and entries past
/// [`MAX_EFFORTS_PER_MODEL`] are left out and counted. A `None` candidate is an entry with no usable id. Labels are `None` (FerroDeck
/// shows the id).
pub(crate) fn efforts(
    candidates: impl IntoIterator<Item = Option<String>>,
    report: &mut ParseReport,
) -> Vec<EffortOption> {
    let mut seen = BTreeSet::new();
    let mut efforts = Vec::new();
    for candidate in candidates {
        let id = candidate
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES && !has_control(id));
        match id {
            Some(id) if efforts.len() < MAX_EFFORTS_PER_MODEL && seen.insert(id.to_owned()) => {
                efforts.push(EffortOption {
                    id: id.to_owned(),
                    label: None,
                });
            }
            _ => report.skipped_efforts += 1,
        }
    }
    efforts
}

/// `default` (trimmed) if `efforts` lists it; otherwise `None`, counted in
/// [`ParseReport::unlisted_default_efforts`] when a nonblank default was given.
pub(crate) fn default_effort(
    default: Option<&Value>,
    efforts: &[EffortOption],
    report: &mut ParseReport,
) -> Option<String> {
    let default = default
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if efforts.iter().any(|e| e.id == default) {
        Some(default.to_owned())
    } else {
        report.unlisted_default_efforts += 1;
        None
    }
}

/// Collects models in display order, keeping the first row for each id and at most one default.
#[derive(Default)]
pub(crate) struct ModelList {
    models: Vec<ModelOption>,
    ids: BTreeSet<String>,
    has_default: bool,
}

impl ModelList {
    /// Whether an earlier model already uses `id`.
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// The listed model with `id`, to fill a field a later row supplies.
    pub(crate) fn get_mut(&mut self, id: &str) -> Option<&mut ModelOption> {
        if !self.ids.contains(id) {
            return None;
        }
        self.models.iter_mut().find(|m| m.id == id)
    }

    /// Add `model`, whose id must not be listed yet. A second default loses its flag.
    pub(crate) fn push(&mut self, mut model: ModelOption, report: &mut ParseReport) {
        debug_assert!(!self.ids.contains(&model.id));
        if model.is_default {
            if self.has_default {
                model.is_default = false;
                report.extra_default_models += 1;
            }
            self.has_default = true;
        }
        self.ids.insert(model.id.clone());
        self.models.push(model);
    }

    /// The models, cut to the first [`MAX_MODELS`].
    pub(crate) fn finish(mut self, report: &mut ParseReport) -> Vec<ModelOption> {
        if self.models.len() > MAX_MODELS {
            report.truncated_models += self.models.len() - MAX_MODELS;
            self.models.truncate(MAX_MODELS);
        }
        self.models
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_with_control_characters_are_skipped() {
        for bad in ["grok\u{1b}[2J", "a\u{0}b", "a\u{7f}", "a\u{85}b", "a\tb"] {
            assert_eq!(
                row_id(Some(&json!(bad))),
                Err(SkipReason::ControlCharacter),
                "{bad:?}"
            );
            assert_eq!(trimmed_id(Some(bad)), Err(SkipReason::ControlCharacter));
        }
        // Surrounding whitespace (including newlines) is trimmed, not refused.
        assert_eq!(trimmed_id(Some("\n grok-4 \t")), Ok("grok-4".to_owned()));
        assert_eq!(trimmed_id(Some(" ")), Err(SkipReason::MissingId));
        assert_eq!(trimmed_id(None), Err(SkipReason::MissingId));
    }

    #[test]
    fn labels_and_efforts_with_control_characters_are_dropped() {
        let mut report = ParseReport::default();
        assert_eq!(label(Some(&json!("Grok\u{1b}[31m")), &mut report), None);
        assert_eq!(
            label(Some(&json!("Grok «4» é")), &mut report).as_deref(),
            Some("Grok «4» é")
        );
        assert_eq!(report.control_character_labels, 1);
        let kept = efforts(
            [
                Some("low".to_owned()),
                Some("hi\u{7}gh".to_owned()),
                Some("max".to_owned()),
            ],
            &mut report,
        );
        let ids: Vec<_> = kept.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["low", "max"]);
        assert_eq!(report.skipped_efforts, 1);
    }

    #[test]
    fn selectable_windows_are_capped_and_keep_the_default() {
        let mut report = ParseReport::default();
        let many: Vec<Value> = (1..=40u64).rev().map(|n| json!(n * 1000)).collect();
        let windows = selectable_windows(Some(40_000), &many, &mut report);
        assert_eq!(windows.len(), MAX_SELECTABLE_WINDOWS);
        assert!(windows.contains(&40_000));
        assert!(windows.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            windows[..31],
            (1..=31u64).map(|n| n * 1000).collect::<Vec<_>>()[..]
        );
        assert_eq!(report.truncated_windows, 40 - MAX_SELECTABLE_WINDOWS);

        let mut report = ParseReport::default();
        let windows = selectable_windows(None, &many, &mut report);
        assert_eq!(windows, (1..=32u64).map(|n| n * 1000).collect::<Vec<_>>());
        assert_eq!(report.truncated_windows, 8);

        // Invalid candidates are counted and left out; repeats and the default collapse.
        let mut report = ParseReport::default();
        let odd = [
            json!(0),
            json!(MAX_JSON_SAFE_INTEGER + 1),
            json!("x"),
            json!(5),
            json!(5),
            json!(9),
        ];
        assert_eq!(selectable_windows(Some(9), &odd, &mut report), [5, 9]);
        assert_eq!(report.invalid_context_windows, 3);
        assert_eq!(report.truncated_windows, 0);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::SystemTime;

    use fl_core::vendor_adapter::{
        CatalogSource, EffortOption, ModelOption, Provenance, VendorCatalog,
    };

    /// Effort options with no labels, in the order given.
    pub(crate) fn efforts(ids: &[&str]) -> Vec<EffortOption> {
        ids.iter()
            .map(|id| EffortOption {
                id: (*id).to_owned(),
                label: None,
            })
            .collect()
    }

    /// A cache-sourced catalog of `models`, validated.
    pub(crate) fn assert_valid(models: Vec<ModelOption>, observed_at: Option<SystemTime>) {
        let catalog = VendorCatalog {
            models,
            models_source: Provenance {
                source: CatalogSource::Cache,
                observed_at,
                max_age: None,
            },
            permission_modes: Vec::new(),
            permission_source: Provenance::built_in(),
        };
        catalog.validate().expect("parsed catalog validates");
    }
}
