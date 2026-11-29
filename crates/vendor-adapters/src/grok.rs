use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::path::Path;

use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, ModelOption, Provenance,
    VendorAdapterError, VendorCatalog,
};
use fl_core::{VendorDoctorContext, VendorUpdateStatus, VendorVersionAdapter};
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::Value;
use serde_json::error::Category;

use crate::catalog_common::{
    ReportSource, file_provenance, log_parse_report, permission_modes_for, read_cache_file,
};
use crate::catalog_parse::{
    ModelList, ParseReport, ParsedCatalog, SkipReason, SkippedRow, context_window,
    selectable_windows, trimmed_id,
};
use crate::doctor::{CONFIG_TOML, configured_updates};

#[derive(Debug)]
pub(crate) struct GrokVersionAdapter;

const AUTO_UPDATE_DISABLED: (&str, &str) = ("GROK_DISABLE_AUTOUPDATER", "1");

#[derive(Default, Deserialize)]
struct GrokConfig {
    #[serde(default)]
    cli: GrokCliConfig,
}

#[derive(Default, Deserialize)]
struct GrokCliConfig {
    auto_update: Option<bool>,
}

impl VendorVersionAdapter for GrokVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }

    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        Some(AUTO_UPDATE_DISABLED)
    }

    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        if let Some(disable) = context.var(AUTO_UPDATE_DISABLED.0) {
            let Some(disable) = disable.to_str() else {
                return VendorUpdateStatus::Unknown("unrecognised value");
            };
            // The vendor treats these values as unset, case-insensitively.
            if !["", "0", "false", "off", "no"]
                .iter()
                .any(|falsy| disable.eq_ignore_ascii_case(falsy))
            {
                return VendorUpdateStatus::Disabled;
            }
        }
        // These opt-in overlays can supersede the user file. Don't read inline config
        // from the environment or assume the base setting would still be effective.
        for (key, reason) in [
            ("GROK_CONFIG", "GROK_CONFIG overlay"),
            ("GROK_CONFIG_PATH", "GROK_CONFIG_PATH overlay"),
        ] {
            if context.var(key).is_some_and(|value| !value.is_empty()) {
                return VendorUpdateStatus::Unknown(reason);
            }
        }
        let Some(home) = context.config_home("GROK_HOME", ".grok") else {
            return VendorUpdateStatus::Unknown("config directory unavailable");
        };
        configured_updates(
            &home.join("config.toml"),
            &CONFIG_TOML,
            |source| toml::from_str::<GrokConfig>(source).ok(),
            |config| config.cli.auto_update.unwrap_or(true),
        )
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        if !executable.is_absolute() || !executable.parent()?.ends_with(".grok/downloads") {
            return None;
        }
        // Some native releases put the version in the target of the `grok` link.
        // An unversioned executable or a copied launcher offers no such evidence.
        let name = executable.file_name()?.to_str()?.strip_prefix("grok-")?;
        let name = name.strip_suffix(".exe").unwrap_or(name);
        let version = [
            "-linux-aarch64",
            "-linux-x86_64",
            "-macos-aarch64",
            "-macos-x86_64",
            "-windows-aarch64",
            "-windows-x86_64",
        ]
        .into_iter()
        .find_map(|target| name.strip_suffix(target))?;
        crate::valid_release_version(version).map(str::to_owned)
    }
}

/// Grok models FerroDeck and the Hub offer when the CLI's model cache is missing.
const GROK_BUILT_IN_MODELS: [&str; 4] = ["grok-4.7", "grok-4.7-build-fast", "grok-4.6", "grok-4.5"];

/// The model cache the Grok CLI writes, relative to the home directory. The Hub reads the same
/// file for context windows.
const GROK_MODELS_CACHE: &str = ".grok/models_cache.json";

/// The Grok [`Catalog`]: models and context windows from the CLI's model cache, else built in.
///
/// Grok offers no efforts (owner decision D-b, #635). Permission postures are always built in.
///
/// The cache answer has no maximum age (`max_age: None`). The file's age says nothing about
/// whether its list is current: the CLI rewrites it when it refreshes its own list. So the Hub
/// does not mark an old file stale.
///
/// [`Catalog::reads_vendor_files`] is `true`: the Hub reads the cache again about every 30 s,
/// also after the built-in answer for a missing cache file, so a cache file that the CLI writes
/// or rewrites later is seen without `?refresh=1` or a restart.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct GrokCatalogAdapter;

impl Adapter for GrokCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }
}

impl Catalog for GrokCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "xAI Grok".to_owned(),
            colour: ColourToken::Amber,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        grok_catalog(
            GROK_BUILT_IN_MODELS
                .into_iter()
                .map(|id| grok_model(id.to_owned(), None, Vec::new()))
                .collect(),
            Provenance::built_in(),
        )
    }

    /// `<home>/.grok/models_cache.json`, parsed by [`parse_grok_models_cache`]. A missing file,
    /// or one that offers no usable model, gives [`Catalog::built_in`]. A file that is not JSON
    /// or has no `models` object is a `Protocol` error with fixed text: no file content is ever
    /// put in an error, because the Hub shows it to the Owner and writes it to its log.
    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let vendor = self.vendor_id();
        let Some((bytes, meta)) = read_cache_file(cx, vendor, GROK_MODELS_CACHE)? else {
            return Ok(self.built_in());
        };
        let protocol = |problem: &str| VendorAdapterError::Protocol {
            vendor: vendor.to_owned(),
            reason: format!("grok model cache `~/{GROK_MODELS_CACHE}` {problem}"),
        };
        let parsed = parse_grok_models_cache(&bytes).map_err(|error| protocol(error.as_str()))?;
        log_parse_report(vendor, &parsed.report, ReportSource::CacheFile);
        if parsed.models.is_empty() {
            return Ok(self.built_in());
        }
        let catalog = grok_catalog(parsed.models, file_provenance(&meta, None));
        // The parser only gives valid models; this guards that promise without echoing ids.
        catalog
            .validate()
            .map_err(|_| protocol("gives an invalid catalog"))?;
        Ok(catalog)
    }

    /// The CLI writes and rewrites `~/.grok/models_cache.json` at any time.
    fn reads_vendor_files(&self) -> bool {
        true
    }
}

/// Why a Grok model cache cannot be used at all. Fixed text: never file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrokCacheError {
    /// Not JSON (a syntax error or early end), or not UTF-8.
    InvalidJson,
    /// JSON, but the top level is not an object with a `models` object.
    WrongShape,
}

impl GrokCacheError {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "is not valid JSON",
            Self::WrongShape => "has the wrong shape",
        }
    }
}

/// Parse the bytes of Grok's `models_cache.json` (bytes in, values out; no I/O).
///
/// The models are the keys of the top-level `models` object whose `info.hidden` is not `true`,
/// in FILE order, with `info.context_window` and the sizes in `info.context_windows` (see
/// [`selectable_windows`]). FILE order is the "vendor cache order" the owner chose for Codex;
/// the Hub's discovery lists them in alphabetical key order today only because `serde_json`
/// sorts object keys (the workspace does not enable `preserve_order`). A key that the object
/// repeats is read as discovery reads it: the last entry's data wins (see `OrderedEntries`). An
/// entry that is not an object is a visible model with no windows, as discovery reads it.
///
/// One bad entry never discards the list. As the Codex and Muse parsers do (`catalog_parse`), a
/// key that is blank, longer than `MAX_ID_BYTES` or holds a control character is skipped; a
/// padded key is trimmed, and a trimmed key that an earlier entry already gave is skipped;
/// invalid windows (zero, not an integer, or above 2^53 - 1) are left out; past
/// `MAX_SELECTABLE_WINDOWS` windows and `MAX_MODELS` models the list is cut. Each case is
/// counted in the [`ParseReport`].
pub(crate) fn parse_grok_models_cache(bytes: &[u8]) -> Result<ParsedCatalog, GrokCacheError> {
    let cache: GrokModelsCache = serde_json::from_slice(bytes).map_err(|error| {
        // The error's own text can quote file content, so only its category is kept.
        match error.classify() {
            Category::Data => GrokCacheError::WrongShape,
            Category::Syntax | Category::Eof | Category::Io => GrokCacheError::InvalidJson,
        }
    })?;
    let mut report = ParseReport::default();
    let mut list = ModelList::default();
    for (index, (key, entry)) in cache.models.0.into_iter().enumerate() {
        let skip = |reason| SkippedRow {
            file: None,
            index,
            reason,
        };
        if entry.pointer("/info/hidden").and_then(Value::as_bool) == Some(true) {
            report.hidden_rows += 1;
            continue;
        }
        let id = match trimmed_id(Some(&key)) {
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
        let info = entry.get("info");
        let window = context_window(info.and_then(|i| i.get("context_window")), &mut report);
        let offered = info
            .and_then(|i| i.get("context_windows"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let windows = selectable_windows(window, offered, &mut report);
        list.push(grok_model(id, window, windows), &mut report);
    }
    Ok(ParsedCatalog {
        models: list.finish(&mut report),
        fetched_at: None,
        report,
    })
}

fn grok_catalog(models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    VendorCatalog {
        models,
        models_source,
        permission_modes: permission_modes_for(Vendor::Grok),
        permission_presets: crate::catalog_common::default_presets(Vendor::Grok),
        permission_source: Provenance::built_in(),
    }
}

fn grok_model(
    id: String,
    context_window: Option<u64>,
    selectable_windows: Vec<u64>,
) -> ModelOption {
    ModelOption {
        id,
        label: None,
        is_default: false,
        efforts: Vec::new(),
        default_effort: None,
        effort_required: false,
        context_window,
        selectable_windows,
    }
}

/// The parts of Grok's `models_cache.json` the catalog reads.
#[derive(Deserialize)]
struct GrokModelsCache {
    models: OrderedEntries,
}

/// A JSON object's entries in file order. `serde_json` sorts object keys (the workspace never
/// enables `preserve_order`), and list order is display order.
///
/// A key that the object repeats gives one entry, as a `serde_json` map does: the LAST
/// occurrence's value, at the position of the FIRST occurrence. So a repeated model id in the
/// cache is not a duplicate-id error, and the Hub's discovery and the catalog agree on its data.
struct OrderedEntries(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for OrderedEntries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = OrderedEntries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of models")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, Value)> = Vec::new();
                let mut positions: HashMap<String, usize> = HashMap::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    match positions.entry(key) {
                        Entry::Occupied(seen) => entries[*seen.get()].1 = value,
                        Entry::Vacant(new) => {
                            entries.push((new.key().clone(), value));
                            new.insert(entries.len() - 1);
                        }
                    }
                }
                Ok(OrderedEntries(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_parse::test_support::assert_valid;
    use fl_core::vendor_adapter::{MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_MODELS};
    use serde_json::json;

    fn parse(value: &Value) -> ParsedCatalog {
        let parsed = parse_grok_models_cache(value.to_string().as_bytes()).unwrap();
        assert_valid(parsed.models.clone(), None);
        parsed
    }

    fn ids(parsed: &ParsedCatalog) -> Vec<&str> {
        parsed.models.iter().map(|m| m.id.as_str()).collect()
    }

    fn skipped(parsed: &ParsedCatalog) -> Vec<(usize, SkipReason)> {
        parsed
            .report
            .skipped_rows
            .iter()
            .map(|row| (row.index, row.reason.clone()))
            .collect()
    }

    /// Bad keys are skipped or trimmed and reported; the other models stay.
    #[test]
    fn bad_ids_are_skipped_and_the_rest_kept() {
        let long = "g".repeat(MAX_ID_BYTES + 1);
        let at_limit = "g".repeat(MAX_ID_BYTES);
        // serde_json sorts the keys of a `Map`, so build the text in this order by hand.
        let text = format!(
            "{{\"models\": {{{}}}}}",
            [
                "grok-a",
                "",
                "   ",
                " grok-b ",
                long.as_str(),
                "grok\\u001b[2J",
                "grok-a ",
                at_limit.as_str(),
                "hidden"
            ]
            .iter()
            .map(|key| {
                let entry = if *key == "hidden" {
                    r#"{"info": {"hidden": true}}"#
                } else {
                    "{}"
                };
                format!("\"{key}\": {entry}")
            })
            .collect::<Vec<_>>()
            .join(", ")
        );
        let parsed = parse_grok_models_cache(text.as_bytes()).unwrap();
        assert_valid(parsed.models.clone(), None);
        assert_eq!(ids(&parsed), ["grok-a", "grok-b", at_limit.as_str()]);
        assert_eq!(
            skipped(&parsed),
            [
                (1, SkipReason::MissingId),
                (2, SkipReason::MissingId),
                (
                    4,
                    SkipReason::IdTooLong {
                        len: MAX_ID_BYTES + 1
                    }
                ),
                (5, SkipReason::ControlCharacter),
                (6, SkipReason::DuplicateId("grok-a".to_owned())),
            ]
        );
        assert_eq!(parsed.report.hidden_rows, 1);
    }

    /// Invalid windows are left out, too many are cut (keeping the default), and the model
    /// stays; an entry that is not an object is a model with no windows, as discovery reads it.
    #[test]
    fn bad_windows_are_dropped_and_the_model_kept() {
        let many: Vec<u64> = (1..=40).map(|n| n * 1000).collect();
        let parsed = parse(&json!({"models": {
            "grok-big": {"info": {"context_window": MAX_JSON_SAFE_INTEGER + 1,
                                  "context_windows": [MAX_JSON_SAFE_INTEGER + 1, 0, -5, "x", 8000]}},
            "grok-many": {"info": {"context_window": 40_000, "context_windows": many}},
            "grok-edge": {"info": {"context_window": MAX_JSON_SAFE_INTEGER}},
            "grok-plain": 7
        }}));
        let by_id = |id: &str| parsed.models.iter().find(|m| m.id == id).unwrap();
        let big = by_id("grok-big");
        assert_eq!(big.context_window, None);
        assert_eq!(big.selectable_windows, [8000]);
        let many = by_id("grok-many");
        assert_eq!(many.context_window, Some(40_000));
        assert_eq!(many.selectable_windows.len(), 32);
        assert!(many.selectable_windows.contains(&40_000));
        let edge = by_id("grok-edge");
        assert_eq!(edge.context_window, Some(MAX_JSON_SAFE_INTEGER));
        assert_eq!(edge.selectable_windows, [MAX_JSON_SAFE_INTEGER]);
        let plain = by_id("grok-plain");
        assert_eq!(
            (plain.context_window, plain.selectable_windows.len()),
            (None, 0)
        );
        assert_eq!(parsed.report.invalid_context_windows, 5);
        assert_eq!(parsed.report.truncated_windows, 8);
    }

    /// Past `MAX_MODELS` the list is cut to the first models in file order.
    #[test]
    fn too_many_models_are_cut_in_file_order() {
        let text = format!(
            "{{\"models\": {{{}}}}}",
            (0..MAX_MODELS + 10)
                .rev()
                .map(|n| format!("\"grok-{n:03}\": {{}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let parsed = parse_grok_models_cache(text.as_bytes()).unwrap();
        assert_valid(parsed.models.clone(), None);
        assert_eq!(parsed.models.len(), MAX_MODELS);
        assert_eq!(parsed.models[0].id, format!("grok-{:03}", MAX_MODELS + 9));
        assert_eq!(parsed.report.truncated_models, 10);
    }

    /// A file that cannot be used at all gives a fixed reason, never its content.
    #[test]
    fn unusable_files_give_a_kind_not_content() {
        for (text, expected) in [
            (
                r#"{"models": {"TOPSECRET-token-abc": "#,
                GrokCacheError::InvalidJson,
            ),
            ("TOPSECRET-token-abc", GrokCacheError::InvalidJson),
            (
                r#"{"models": "TOPSECRET-token-abc"}"#,
                GrokCacheError::WrongShape,
            ),
            (
                r#"{"models": ["TOPSECRET-token-abc"]}"#,
                GrokCacheError::WrongShape,
            ),
            (
                r#"{"version": "TOPSECRET-token-abc"}"#,
                GrokCacheError::WrongShape,
            ),
            (r#"["TOPSECRET-token-abc"]"#, GrokCacheError::WrongShape),
        ] {
            assert_eq!(
                parse_grok_models_cache(text.as_bytes()).err(),
                Some(expected),
                "{text}"
            );
        }
        assert_eq!(GrokCacheError::InvalidJson.as_str(), "is not valid JSON");
        assert_eq!(GrokCacheError::WrongShape.as_str(), "has the wrong shape");
    }
}
