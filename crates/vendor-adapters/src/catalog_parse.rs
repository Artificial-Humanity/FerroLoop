//! Shared pieces of the vendor cache-file parsers ([`crate::codex_catalog`] and
//! [`crate::muse_catalog`]).
//!
//! The parsers take bytes and return values: they read no files and no clock. They never fail on
//! a bad row. A row that cannot become a valid [`fl_core::vendor_adapter::ModelOption`] is left out and counted in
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
//! [`fl_core::vendor_adapter::MAX_MODELS`] (the first ones in display order are kept), context windows are positive and at
//! most [`fl_core::vendor_adapter::MAX_JSON_SAFE_INTEGER`], selectable windows are capped at [`fl_core::vendor_adapter::MAX_SELECTABLE_WINDOWS`], at
//! most one model is the default, and a default effort is one of the listed efforts.
//!
//! **Control characters** ([`char::is_control`]) are refused by `validate()` in ids and labels.
//! A row whose trimmed id has one is skipped ([`SkipReason::ControlCharacter`]), an effort id with
//! one is skipped like any unusable effort, and a label with one is dropped (the model stays and
//! FerroDeck shows its id), counted in [`ParseReport::control_character_labels`].

use std::collections::BTreeSet;

pub(crate) use ferrohost_adapter_support::catalog::{
    ModelList, ParseError, ParseReport, ParsedCatalog, SkipReason, SkippedFile, SkippedRow,
    context_window, trimmed_id,
};
use fl_core::vendor_adapter::{EffortOption, MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES, MAX_LABEL_BYTES};
use serde_json::Value;

/// Parse `bytes` as JSON.
pub(crate) fn parse_json(bytes: &[u8]) -> Result<Value, ParseError> {
    serde_json::from_slice(bytes).map_err(|e| ParseError::InvalidJson(e.classify()))
}

/// A row's model id: the trimmed string, if nonempty, at most [`MAX_ID_BYTES`] long and free of
/// control characters.
pub(crate) fn row_id(value: Option<&Value>) -> Result<String, SkipReason> {
    trimmed_id(value.and_then(Value::as_str))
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

/// Build an effort list from candidate ids in display order. Each id is trimmed; blank ids, ids
/// longer than [`MAX_ID_BYTES`] or with a control character, repeats and entries past
/// [`MAX_EFFORTS_PER_MODEL`] are left out and counted. A `None` candidate is an entry with no
/// usable id. Labels come from the shared table (`catalog_common::effort_label`); an id not in it
/// has no label, and FerroDeck shows the id.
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
                efforts.push(crate::catalog_common::effort(id));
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
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::SystemTime;

    use fl_core::vendor_adapter::{
        CatalogSource, EffortOption, ModelOption, Provenance, VendorCatalog,
    };

    /// Effort options in the order given, labelled as the parsers label them.
    pub(crate) fn efforts(ids: &[&str]) -> Vec<EffortOption> {
        crate::catalog_common::efforts(ids)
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
            permission_presets: Vec::new(),
            permission_source: Provenance::built_in(),
        };
        catalog.validate().expect("parsed catalog validates");
    }
}
