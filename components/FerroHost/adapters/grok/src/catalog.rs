use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;

use ferrohost_adapter_support::cache::{file_provenance, read_cache_file};
use ferrohost_adapter_support::catalog::{
    ModelList, ParseReport, ParsedCatalog, SkipReason, SkippedRow, context_window,
    selectable_windows, trimmed_id,
};
use ferrohost_contracts::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, ModelContextLookup,
    ModelOption, Provenance, VendorAdapterError, VendorCatalog,
};
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::Value;
use serde_json::error::Category;

/// Grok models FerroDeck and the Hub offer when the CLI's model cache is missing.
const GROK_BUILT_IN_MODELS: [&str; 4] = ["grok-4.7", "grok-4.7-build-fast", "grok-4.6", "grok-4.5"];

/// The model cache the Grok CLI writes, relative to the home directory. The Hub reads the same
/// file for context windows.
const GROK_MODELS_CACHE: &str = ".grok/models_cache.json";

/// The Grok [`Catalog`]: models and context windows from the CLI's model cache, else built in.
///
/// Grok offers no efforts. The application supplies portable permission choices separately.
///
/// The cache answer has no maximum age (`max_age: None`). The file's age says nothing about
/// whether its list is current: the CLI rewrites it when it refreshes its own list. So the Hub
/// does not mark an old file stale.
///
/// [`Catalog::reads_vendor_files`] is `true`: the Hub reads the cache again about every 30 s,
/// also after the built-in answer for a missing cache file, so a cache file that the CLI writes
/// or rewrites later is seen without `?refresh=1` or a restart.
#[derive(Debug, Default, Clone, Copy)]
pub struct GrokCatalogAdapter {
    report_parse: Option<fn(&ParseReport)>,
}

impl GrokCatalogAdapter {
    /// Send parser diagnostics to the application after a cache parses. Missing or failed reads
    /// never report a clean parse.
    pub fn with_parse_report(report_parse: fn(&ParseReport)) -> Self {
        Self {
            report_parse: Some(report_parse),
        }
    }
}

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

    /// Read `<home>/.grok/models_cache.json`. A missing file or one that offers no usable
    /// model gives [`Catalog::built_in`]. Malformed caches give a `Protocol` error with a
    /// fixed message that the Hub can show and log.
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
        if let Some(report_parse) = self.report_parse {
            report_parse(&parsed.report);
        }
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

    fn lookup_model_context(
        &self,
        model_id: &str,
        read_cache: &dyn Fn(&str) -> Option<String>,
    ) -> ModelContextLookup {
        let Some(cache) = read_cache("models_cache.json") else {
            return ModelContextLookup::Unreadable;
        };
        lookup_model_context(&cache, model_id)
    }
}

/// Why a Grok model cache cannot be used at all. Fixed text: never file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrokCacheError {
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
fn parse_grok_models_cache(bytes: &[u8]) -> Result<ParsedCatalog, GrokCacheError> {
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
        let windows = selectable_windows(window, offered_windows(info), &mut report);
        list.push(grok_model(id, window, windows), &mut report);
    }
    Ok(ParsedCatalog {
        models: list.finish(&mut report),
        fetched_at: None,
        report,
    })
}

/// Launch context evidence uses exact cache keys, including hidden models, and the full native
/// range of positive window sizes. The discovery caller caps the file it supplies.
fn lookup_model_context(cache: &str, model_id: &str) -> ModelContextLookup {
    let Ok(cache) = serde_json::from_str::<Value>(cache) else {
        return ModelContextLookup::Unreadable;
    };
    let Some(models) = cache.get("models") else {
        return ModelContextLookup::Unreadable;
    };
    let Some(entry) = models.get(model_id) else {
        return ModelContextLookup::Absent;
    };
    let Some(info) = entry.get("info") else {
        return ModelContextLookup::Unreadable;
    };
    let window = info
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let mut offered: Vec<u64> = offered_windows(Some(info))
        .iter()
        .filter_map(Value::as_u64)
        .filter(|&n| n > 0)
        .collect();
    offered.sort_unstable();
    offered.dedup();
    ModelContextLookup::Found { window, offered }
}

fn offered_windows(info: Option<&Value>) -> &[Value] {
    info.and_then(|info| info.get("context_windows"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn grok_catalog(models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    VendorCatalog {
        models,
        models_source,
        permission_modes: Vec::new(),
        permission_presets: Vec::new(),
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
    use ferrohost_contracts::{MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_MODELS};
    use serde_json::json;

    fn parse(value: &Value) -> ParsedCatalog {
        let parsed = parse_grok_models_cache(value.to_string().as_bytes()).unwrap();
        grok_catalog(parsed.models.clone(), Provenance::built_in())
            .validate()
            .unwrap();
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
        grok_catalog(parsed.models.clone(), Provenance::built_in())
            .validate()
            .unwrap();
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
        grok_catalog(parsed.models.clone(), Provenance::built_in())
            .validate()
            .unwrap();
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
