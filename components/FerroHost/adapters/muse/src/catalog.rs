//! The Muse CLI writes one model catalog per provider profile. File and row order determine
//! model order, while duplicate rows can fill a missing context limit.
//! Only visible models are offered, excluding asset generation and contributor variants.
//! The launch default replaces the defaults recorded in the cache.

use std::path::PathBuf;

use ferrohost_adapter_support::cache::{CacheFile, CacheRoot, cache_provenance, read_cache_dir};
use ferrohost_adapter_support::catalog::{
    ModelList, ParseError, ParseReport, SkipReason, SkippedFile, SkippedRow, context_window,
    effort, label, parse_efforts, trimmed_id,
};
use ferrohost_contracts::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, ModelOption, Provenance,
    VendorAdapterError, VendorCatalog,
};
use ferrohost_muse_model_evidence::{CatalogRow, catalog_rows};
use ferrohost_muse_terminal::{MUSE_CATALOG_MODELS, MUSE_DEFAULT_MODEL, TIER_ORDER};

/// Efforts offered when no usable vendor model file is available.
pub const MUSE_BUILT_IN_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
/// Tiers the launcher accepts but that the catalog does not offer.
pub const WITHHELD_TIERS: [&str; 2] = ["none", "ultra"];

const XDG_DATA_HOME: &str = "XDG_DATA_HOME";
const XDG_CATALOG: &str = "muse/model-catalog";
const HOME_CATALOG: &str = ".local/share/muse/model-catalog";
const MAX_CATALOG_FILES: usize = 64;
const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;

/// Muse models and efforts from the CLI's model catalogs, with a built-in fallback. The
/// application supplies portable permission choices separately.
#[derive(Debug, Default, Clone, Copy)]
pub struct MuseCatalogAdapter {
    report_parse: Option<fn(&ParseReport)>,
}

impl MuseCatalogAdapter {
    /// Send parse and read diagnostics to the application after a directory is read and the
    /// catalog has a usable answer. Missing directories and failed reads do not report a parse.
    pub fn with_parse_report(report_parse: fn(&ParseReport)) -> Self {
        Self {
            report_parse: Some(report_parse),
        }
    }
}

impl Adapter for MuseCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        "muse"
    }
}

impl Catalog for MuseCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Muse Code".to_owned(),
            colour: ColourToken::Cyan,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        let models = MUSE_CATALOG_MODELS
            .into_iter()
            .map(|id| ModelOption {
                id: id.to_owned(),
                label: None,
                is_default: false,
                efforts: MUSE_BUILT_IN_EFFORTS.into_iter().map(effort).collect(),
                default_effort: None,
                effort_required: false,
                context_window: None,
                selectable_windows: Vec::new(),
            })
            .collect();
        muse_catalog(models, Provenance::built_in())
    }

    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let vendor = self.vendor_id();
        let setting = cx.var(XDG_DATA_HOME).map(PathBuf::from);
        let (root, relative, shown) = match setting.as_deref() {
            Some(path) if path.is_absolute() => (
                CacheRoot::Setting {
                    name: "$XDG_DATA_HOME",
                    path,
                },
                XDG_CATALOG,
                "$XDG_DATA_HOME/muse/model-catalog",
            ),
            _ => (
                CacheRoot::Home,
                HOME_CATALOG,
                "~/.local/share/muse/model-catalog",
            ),
        };
        let Some(dir) = read_cache_dir(
            cx,
            vendor,
            root,
            relative,
            MAX_CATALOG_FILES,
            MAX_CATALOG_BYTES,
        )?
        else {
            return Ok(self.built_in());
        };
        let protocol = |problem: &str| VendorAdapterError::Protocol {
            vendor: vendor.to_owned(),
            reason: format!("muse model catalog `{shown}` {problem}"),
        };
        let mut report = ParseReport {
            unread_files: dir.unread,
            refused_files: dir.refused,
            ..ParseReport::default()
        };
        let models = parse_catalog(&dir.files, &mut report).map_err(|error| {
            protocol(match error {
                ParseError::InvalidJson(_) => {
                    "has no usable file; the first file is not valid JSON"
                }
                ParseError::WrongShape(_) => {
                    "has no usable file; the first file has the wrong shape"
                }
            })
        })?;
        let catalog = if models.is_empty() {
            self.built_in()
        } else {
            let modified = dir.files.iter().filter_map(|file| file.modified).max();
            let catalog = muse_catalog(models, cache_provenance(modified, None));
            catalog
                .validate()
                .map_err(|_| protocol("gives an invalid catalog"))?;
            catalog
        };
        if let Some(report_parse) = self.report_parse {
            report_parse(&report);
        }
        Ok(catalog)
    }

    fn reads_vendor_files(&self) -> bool {
        true
    }
}

fn muse_catalog(mut models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    for model in &mut models {
        model.is_default = model.id == MUSE_DEFAULT_MODEL;
    }
    VendorCatalog {
        models,
        models_source,
        permission_modes: Vec::new(),
        permission_presets: Vec::new(),
        permission_source: Provenance::built_in(),
    }
}

/// Files are already in name order. The first visible row supplies the label and efforts.
/// Later visible rows can supply the first valid context limit for the same trimmed id.
fn parse_catalog(
    files: &[CacheFile],
    report: &mut ParseReport,
) -> Result<Vec<ModelOption>, ParseError> {
    let mut list = ModelList::default();
    let mut any_usable = false;
    for file in files {
        let rows = match serde_json::from_slice(&file.bytes)
            .map_err(|error| ParseError::InvalidJson(error.classify()))
            .and_then(|catalog| {
                catalog_rows(catalog).map_err(|error| ParseError::WrongShape(error.description()))
            }) {
            Ok(rows) => rows,
            Err(error) => {
                report.skipped_files.push(SkippedFile {
                    name: file.name.clone(),
                    error,
                });
                continue;
            }
        };
        any_usable = true;
        for (index, row) in rows.iter().enumerate() {
            let skip = |reason| SkippedRow {
                file: Some(file.name.clone()),
                index,
                reason,
            };
            let Some(row) = CatalogRow::from_value(row) else {
                report.skipped_rows.push(skip(SkipReason::NotAnObject));
                continue;
            };
            if !row.is_visible {
                report.hidden_rows += 1;
                continue;
            }
            let id = match trimmed_id(row.model_id.and_then(serde_json::Value::as_str)) {
                Ok(id) => id,
                Err(reason) => {
                    report.skipped_rows.push(skip(reason));
                    continue;
                }
            };
            if is_hidden_id(&id) {
                report.hidden_rows += 1;
                continue;
            }
            if let Some(first) = list.get_mut(&id) {
                if first.context_window.is_none() {
                    first.context_window = context_window(row.context_limit, report);
                }
                report.skipped_rows.push(skip(SkipReason::DuplicateId(id)));
                continue;
            }
            let model = ModelOption {
                id,
                label: label(row.display_label, report),
                // Cache defaults do not affect the native launch default.
                is_default: false,
                efforts: parse_efforts(offered_tiers(&row), report),
                default_effort: None,
                effort_required: false,
                context_window: context_window(row.context_limit, report),
                selectable_windows: Vec::new(),
            };
            list.push(model, report);
        }
    }
    if !any_usable && let Some(file) = report.skipped_files.first() {
        return Err(file.error.clone());
    }
    Ok(list.finish(report))
}

fn is_hidden_id(id: &str) -> bool {
    // Exclude the exact affixes, including their hyphens, independently of ASCII case.
    const PREFIX: &[u8] = b"assetgen-";
    const SUFFIX: &[u8] = b"-contributor";
    let bytes = id.as_bytes();
    bytes
        .get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        || bytes
            .len()
            .checked_sub(SUFFIX.len())
            .is_some_and(|offset| bytes[offset..].eq_ignore_ascii_case(SUFFIX))
}

fn offered_tiers(row: &CatalogRow<'_>) -> Vec<Option<String>> {
    let mut tiers: Vec<_> = row
        .effort_tiers()
        .map(|tier| tier.map(|tier| tier.trim().to_ascii_lowercase()))
        .filter(|tier| {
            !tier
                .as_deref()
                .is_some_and(|tier| WITHHELD_TIERS.contains(&tier))
        })
        .collect();
    // Known tiers precede unknown tiers, which keep their original order.
    tiers.sort_by_key(|tier| {
        tier.as_deref()
            .and_then(|tier| TIER_ORDER.iter().position(|&known| known == tier))
            .unwrap_or(TIER_ORDER.len())
    });
    tiers
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrohost_contracts::{
        MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_MODELS,
    };
    use serde_json::{Value, json};

    fn parse_rows(rows: Value) -> (Vec<ModelOption>, ParseReport) {
        let file = CacheFile {
            name: "test.json".into(),
            bytes: serde_json::to_vec(&json!({"rows": rows})).unwrap(),
            modified: None,
        };
        let mut report = ParseReport::default();
        let models = parse_catalog(&[file], &mut report).unwrap();
        muse_catalog(models.clone(), Provenance::built_in())
            .validate()
            .unwrap();
        (models, report)
    }

    #[test]
    fn hidden_model_affixes_require_the_hyphen() {
        let (models, report) = parse_rows(json!([
            {"model_id": " ASSETGEN-x ", "visibility": "visible"},
            {"model_id": "foo-Contributor", "visibility": "visible"},
            {"model_id": "assetgenx", "visibility": "visible"},
            {"model_id": "foo-contributor-other", "visibility": "visible"},
            {"model_id": "foocontributor", "visibility": "visible"},
        ]));
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            ["assetgenx", "foo-contributor-other", "foocontributor"]
        );
        assert_eq!(report.hidden_rows, 2);
    }

    #[test]
    fn case_sensitive_ids_use_the_first_valid_visible_context_limit() {
        let (models, report) = parse_rows(json!([
            {"model_id": "Model-A", "visibility": "visible", "display_label": "Bad\u{1b}label",
             "reasoning_effort_variants": ["low", "hi\u{7f}gh"], "context_limit": 0},
            {"model_id": " Model-A ", "visibility": "visible", "context_limit": MAX_JSON_SAFE_INTEGER + 1},
            {"model_id": "Model-A", "visibility": "hidden", "context_limit": 16384},
            {"model_id": "Model-A", "visibility": "visible", "context_limit": 32768},
            {"model_id": "Model-A", "visibility": "visible", "context_limit": 98304},
            {"model_id": "model-a", "visibility": "visible", "context_limit": 4096},
            {"model_id": "model\u{9b}b", "visibility": "visible"},
        ]));
        assert_eq!(models[0].id, "Model-A");
        assert_eq!(models[0].context_window, Some(32_768));
        assert!(models[0].label.is_none());
        assert_eq!(models[0].efforts, [effort("low")]);
        assert_eq!(models[1].id, "model-a");
        assert_eq!(models[1].context_window, Some(4_096));
        assert_eq!(models.len(), 2);
        assert_eq!(report.invalid_context_windows, 2);
        assert_eq!(report.control_character_labels, 1);
        assert_eq!(report.skipped_efforts, 1);
        assert_eq!(report.hidden_rows, 1);
        assert_eq!(
            report.skipped_rows.last().unwrap().reason,
            SkipReason::ControlCharacter
        );
    }

    #[test]
    fn excess_models_and_efforts_are_truncated_in_order() {
        let mut rows =
            vec![json!({"model_id": "x".repeat(MAX_ID_BYTES + 1), "visibility": "visible"})];
        let tiers: Vec<_> = (0..=MAX_EFFORTS_PER_MODEL)
            .map(|index| format!("tier-{index}"))
            .collect();
        rows.extend((0..=MAX_MODELS).map(|index| {
            json!({
                "model_id": format!("model-{index}"),
                "visibility": "visible",
                "reasoning_effort_variants": tiers,
            })
        }));
        let (models, report) = parse_rows(json!(rows));
        assert_eq!(models.len(), MAX_MODELS);
        assert_eq!(
            models.last().unwrap().id,
            format!("model-{}", MAX_MODELS - 1)
        );
        assert_eq!(models[0].efforts.len(), MAX_EFFORTS_PER_MODEL);
        assert_eq!(
            models[0].efforts.last().unwrap().id,
            format!("tier-{}", MAX_EFFORTS_PER_MODEL - 1)
        );
        assert_eq!(report.truncated_models, 1);
        assert_eq!(report.skipped_efforts, MAX_MODELS + 1);
        assert_eq!(
            report.skipped_rows[0].reason,
            SkipReason::IdTooLong {
                len: MAX_ID_BYTES + 1
            }
        );
    }
}
