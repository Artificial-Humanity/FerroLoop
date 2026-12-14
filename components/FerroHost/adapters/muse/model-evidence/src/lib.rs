//! Evidence from the model-catalog files written by Muse.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogShapeError {
    NotAnObject,
    MissingRowsArray,
}

impl CatalogShapeError {
    pub const fn description(self) -> &'static str {
        match self {
            Self::NotAnObject => "the top level is not a JSON object",
            Self::MissingRowsArray => "`rows` is missing or not an array",
        }
    }
}

pub fn catalog_rows(catalog: Value) -> Result<Vec<Value>, CatalogShapeError> {
    let Value::Object(mut catalog) = catalog else {
        return Err(CatalogShapeError::NotAnObject);
    };
    match catalog.remove("rows") {
        Some(Value::Array(rows)) => Ok(rows),
        _ => Err(CatalogShapeError::MissingRowsArray),
    }
}

/// Raw fields allow consumers to distinguish invalid values from missing ones.
pub struct CatalogRow<'a> {
    pub model_id: Option<&'a Value>,
    pub display_label: Option<&'a Value>,
    pub context_limit: Option<&'a Value>,
    pub is_visible: bool,
    pub is_default: bool,
    reasoning_effort_variants: Option<&'a Value>,
}

impl<'a> CatalogRow<'a> {
    pub fn from_value(value: &'a Value) -> Option<Self> {
        let row = value.as_object()?;
        Some(Self {
            model_id: row.get("model_id"),
            display_label: row.get("display_label"),
            context_limit: row.get("context_limit"),
            is_visible: row.get("visibility").and_then(Value::as_str) == Some("visible"),
            is_default: row.get("is_default").and_then(Value::as_bool) == Some(true),
            reasoning_effort_variants: row.get("reasoning_effort_variants"),
        })
    }

    pub fn effort_tiers(&self) -> impl Iterator<Item = Option<&'a str>> + 'a {
        self.reasoning_effort_variants
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|variant| {
                variant
                    .as_str()
                    .or_else(|| variant.get("tier").and_then(Value::as_str))
            })
    }
}

/// Return the first positive limit for an exact session model ID.
pub fn context_limit_for_model(catalog: Value, model_id: &str) -> Option<u64> {
    catalog_rows(catalog)
        .ok()?
        .iter()
        .filter_map(CatalogRow::from_value)
        .filter(|row| row.model_id.and_then(Value::as_str) == Some(model_id))
        .find_map(|row| row.context_limit.and_then(Value::as_u64).filter(|&n| n > 0))
}

/// Find an exact session model's first positive context limit in native filename order.
///
/// The caller supplies the reader and its read limits. Session discovery includes hidden rows
/// and accepts every lowercase JSON candidate in the nearest catalog directory.
pub fn session_catalog_context_limit(
    transcript_path: &Path,
    model_id: &str,
    mut read_catalog: impl FnMut(&Path) -> Option<Value>,
) -> Option<u64> {
    let catalog = session_catalog_dir(transcript_path)?;
    let mut files: Vec<_> = fs::read_dir(catalog)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
        .iter()
        .find_map(|file| context_limit_for_model(read_catalog(file)?, model_id))
}

fn session_catalog_dir(transcript_path: &Path) -> Option<PathBuf> {
    for ancestor in transcript_path.ancestors() {
        let candidate = ancestor.join("model-catalog");
        if candidate.is_dir() {
            return Some(candidate);
        }
        // Stop at the native data directory before checking any unrelated ancestor catalog.
        if ancestor.file_name().is_some_and(|name| name == "muse")
            || ancestor.join("sessions").is_dir()
        {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exposed_row_preserves_variant_slots_and_raw_context_value() {
        let input = json!({
            "model_id": " Example ", "display_label": null, "visibility": "visible",
            "is_default": true, "context_limit": "-1",
            "reasoning_effort_variants": ["HIGH", {"tier": " low "}, 3, {"name": "unknown"}]
        });
        let row = CatalogRow::from_value(&input).unwrap();
        assert_eq!(row.model_id.and_then(Value::as_str), Some(" Example "));
        assert_eq!(row.display_label, Some(&Value::Null));
        assert_eq!(row.context_limit.and_then(Value::as_str), Some("-1"));
        assert!(row.is_visible && row.is_default);
        assert_eq!(
            row.effort_tiers().collect::<Vec<_>>(),
            [Some("HIGH"), Some(" low "), None, None]
        );
    }

    #[test]
    fn session_context_uses_exact_model_id_and_reads_hidden_rows() {
        let input = json!({
            "rows": [
                {"model_id": "example", "context_limit": 0},
                {"model_id": " example ", "context_limit": 100},
                {"model_id": "EXAMPLE", "context_limit": 200},
                {"model_id": "example", "visibility": "hidden", "context_limit": u64::MAX},
                {"model_id": "example", "visibility": "visible", "context_limit": 500}
            ]
        });
        assert_eq!(
            context_limit_for_model(input.clone(), "example"),
            Some(u64::MAX)
        );
        assert_eq!(
            context_limit_for_model(input.clone(), " example "),
            Some(100)
        );
        assert_eq!(context_limit_for_model(input, "missing"), None);
        assert_eq!(catalog_rows(json!([])), Err(CatalogShapeError::NotAnObject));
        assert_eq!(
            catalog_rows(json!({"rows": {}})),
            Err(CatalogShapeError::MissingRowsArray)
        );
    }
}
