//! Vendor-neutral validation and accounting for models parsed from a native cache.

use std::collections::BTreeSet;
use std::time::SystemTime;

use ferrohost_contracts::{
    EffortOption, MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_LABEL_BYTES,
    MAX_MODELS, MAX_SELECTABLE_WINDOWS, ModelOption,
};
use serde_json::Value;
use serde_json::error::Category;

/// The models a vendor cache file offers, in display order, and what the parser left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedCatalog {
    pub models: Vec<ModelOption>,
    /// When the vendor wrote the list, if the file says so. Always at or after the Unix epoch and
    /// at most [`MAX_JSON_SAFE_INTEGER`] milliseconds after it, so it is a valid
    /// `Provenance::observed_at`.
    pub fetched_at: Option<SystemTime>,
    pub report: ParseReport,
}

/// What a parser left out or changed. All zero or empty for a clean file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParseReport {
    /// Rows left out on purpose: the vendor marks them hidden, or an owner rule hides them.
    pub hidden_rows: usize,
    /// Rows left out because they cannot form a valid model.
    pub skipped_rows: Vec<SkippedRow>,
    /// Files left out because they are not JSON or have the wrong shape (Muse only).
    pub skipped_files: Vec<SkippedFile>,
    /// JSON entries the cache reader left out unread before parsing (Muse only): a directory
    /// named `*.json`, a file past the 1 MiB cap, a file past the 4 MiB budget, or an entry
    /// past the 64-file cap. The log line counts them as skipped files.
    pub unread_files: usize,
    /// JSON entries the cache reader refused before parsing (Muse only): a symbolic link, a
    /// FIFO, a device or a socket. Nothing was read from them.
    pub refused_files: usize,
    /// Effort entries left out: no usable id, a repeat, or past
    /// [`ferrohost_contracts::MAX_EFFORTS_PER_MODEL`].
    /// Efforts withheld by an owner rule (Muse `none` and `ultra`) are not counted.
    pub skipped_efforts: usize,
    /// Default efforts dropped because the model does not list them.
    pub unlisted_default_efforts: usize,
    /// Context windows dropped because they are not a positive integer within
    /// [`MAX_JSON_SAFE_INTEGER`]. A missing or `null` window is not counted.
    pub invalid_context_windows: usize,
    /// Default-model flags dropped because an earlier model already has one. An adapter that
    /// replaces every cache default flag with its own default (Muse) sets this to zero: no
    /// cache flag is used there, so a second one is not a fault.
    pub extra_default_models: usize,
    /// Labels cut to [`ferrohost_contracts::MAX_LABEL_BYTES`].
    pub truncated_labels: usize,
    /// Labels dropped because they contain a control character.
    pub control_character_labels: usize,
    /// Selectable context windows dropped past [`MAX_SELECTABLE_WINDOWS`].
    pub truncated_windows: usize,
    /// Valid models dropped past [`MAX_MODELS`].
    pub truncated_models: usize,
    /// The file has a `fetched_at` that is not an RFC 3339 time within the provenance range.
    pub invalid_fetched_at: bool,
    /// Sources asked live that gave no usable answer while another source answered (the
    /// `local` vendor's engines): they timed out, broke the connection, gave an unusable answer
    /// or have an unusable address setting. An engine that is not running is not counted.
    pub failed_engines: usize,
}

/// A row that the parser left out, by its position in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRow {
    /// The file name, for parsers that read several files.
    pub file: Option<String>,
    /// The zero-based index of the row in its file's model list.
    pub index: usize,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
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
pub struct SkippedFile {
    pub name: String,
    pub error: ParseError,
}

/// The whole input is unusable. Fixed text: never file content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// Only serde's error category is kept (`Syntax`, `Eof`, ...): its message can quote file
    /// content.
    #[error("the file is not valid JSON ({0:?} error)")]
    InvalidJson(Category),
    #[error("the file has the wrong shape: {0}")]
    WrongShape(&'static str),
}

/// Trim a model id and check the catalog's identifier limits.
pub fn trimmed_id(text: Option<&str>) -> Result<String, SkipReason> {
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

/// Trim an optional model label and truncate it at a character boundary. A label with a
/// control character is dropped and counted.
pub fn label(value: Option<&Value>, report: &mut ParseReport) -> Option<String> {
    let text = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    if has_control(text) {
        report.control_character_labels += 1;
        return None;
    }
    if text.len() <= MAX_LABEL_BYTES {
        return Some(text.to_owned());
    }
    report.truncated_labels += 1;
    let end = text.floor_char_boundary(MAX_LABEL_BYTES);
    Some(text[..end].trim_end().to_owned())
}

/// Build efforts in display order, leaving out invalid, repeated and excess entries.
pub fn parse_efforts(
    candidates: impl IntoIterator<Item = Option<String>>,
    report: &mut ParseReport,
) -> Vec<EffortOption> {
    let mut seen = BTreeSet::new();
    let mut efforts = Vec::new();
    for candidate in candidates {
        match trimmed_id(candidate.as_deref()) {
            Ok(id) if efforts.len() < MAX_EFFORTS_PER_MODEL && seen.insert(id.clone()) => {
                efforts.push(effort(&id));
            }
            _ => report.skipped_efforts += 1,
        }
    }
    efforts
}

/// Whether `text` contains a control character, which `validate()` refuses in ids and labels.
fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// Display labels for effort ids shared by vendor catalogs. Unknown ids display as-is.
pub fn effort(id: &str) -> EffortOption {
    let label = match id {
        "minimal" => Some("Minimal"),
        "low" => Some("Low"),
        "medium" => Some("Medium"),
        "high" => Some("High"),
        "xhigh" => Some("Extra high"),
        "max" => Some("Maximum"),
        _ => None,
    };
    EffortOption {
        id: id.to_owned(),
        label: label.map(str::to_owned),
    }
}

/// A positive context window within [`MAX_JSON_SAFE_INTEGER`]. Anything else but a missing or
/// `null` value is counted in [`ParseReport::invalid_context_windows`].
pub fn context_window(value: Option<&Value>, report: &mut ParseReport) -> Option<u64> {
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
pub fn selectable_windows<'a>(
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

/// Collects models in display order, keeping the first row for each id and at most one default.
#[derive(Default)]
pub struct ModelList {
    models: Vec<ModelOption>,
    ids: BTreeSet<String>,
    has_default: bool,
}

impl ModelList {
    /// Whether an earlier model already uses `id`.
    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// The listed model with `id`, to fill a field a later row supplies.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut ModelOption> {
        if !self.ids.contains(id) {
            return None;
        }
        self.models.iter_mut().find(|m| m.id == id)
    }

    /// Add `model`, whose id must not be listed yet. A second default loses its flag.
    pub fn push(&mut self, mut model: ModelOption, report: &mut ParseReport) {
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
    pub fn finish(mut self, report: &mut ParseReport) -> Vec<ModelOption> {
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
                trimmed_id(Some(bad)),
                Err(SkipReason::ControlCharacter),
                "{bad:?}"
            );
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
        let kept = parse_efforts(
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
    fn efforts_get_the_shared_labels() {
        let labelled: Vec<_> = [
            "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "none", "High",
        ]
        .into_iter()
        .map(effort)
        .map(|e| (e.id, e.label))
        .collect();
        let want = [
            ("minimal", Some("Minimal")),
            ("low", Some("Low")),
            ("medium", Some("Medium")),
            ("high", Some("High")),
            ("xhigh", Some("Extra high")),
            ("max", Some("Maximum")),
            ("ultra", None),
            ("none", None),
            ("High", None),
        ]
        .map(|(id, label)| (id.to_owned(), label.map(str::to_owned)));
        assert_eq!(labelled, want);
    }
}
