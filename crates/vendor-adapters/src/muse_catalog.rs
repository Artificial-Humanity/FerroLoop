//! Muse model catalog from the CLI's own `$XDG_DATA_HOME/muse/model-catalog/*.json` files
//! (bytes in, values out).
//!
//! Each file is one JSON object: `schema_version`, `provider_id`, `profile_id`, `source` and
//! `rows`, an array of models. The parser reads only these row fields:
//!
//! | Row field | [`ModelOption`] field |
//! |---|---|
//! | `model_id` (trimmed) | `id` |
//! | `display_label` (trimmed; blank or missing is `None`) | `label` |
//! | `is_default` | `is_default` (the first default wins) |
//! | `reasoning_effort_variants[].tier` (lowercased), minus `none` and `ultra` | `efforts` (shared labels) |
//! | `context_limit`, the first positive one for the id | `context_window` |
//!
//! **Merging.** Files are read in name order and rows in file order; when several rows name the
//! same model (same trimmed id, compared case-sensitively) the first wins and supplies the label, efforts and default flag. The context
//! window is the first positive `context_limit` among the visible rows for that id, so a later
//! row (in the same file or a later one) fills it when the winning row has none. This matches
//! the Hub's lookup (`muse_catalog_context_limit` in `crates/hub/src/discovery.rs`), except that
//! the Hub also reads hidden rows. A file that is not JSON or
//! has no `rows` array is left out and reported; the parse fails only when every given file is
//! unusable. The file-level `source` (observed: `provider_catalog`) is not checked.
//!
//! **Hidden rows.** The Hub reads Muse rows only for context limits and filters none, so these
//! rules are the catalog's own: a row is offered only when its `visibility` is exactly
//! `"visible"` (as Codex rows need `"list"`), and the owner hides every `assetgen-*` and
//! `*-contributor` id even when visible. `roles` is not read: the Hub does not use it and every
//! observed row has an empty list.
//!
//! **Id matching.** Ids are trimmed before any check. The owner hide rule ignores ASCII case
//! (`ASSETGEN-x` and `x-Contributor` are hidden too) and needs the dash (`assetgen1`,
//! `assetgen` and `muse-contributor-x` stay visible). Duplicate detection is case-sensitive:
//! `Muse-A` and `muse-a` are two models.
//!
//! **Context limits.** A `context_limit` above 2^53 − 1
//! ([`MAX_JSON_SAFE_INTEGER`](fl_core::vendor_adapter::MAX_JSON_SAFE_INTEGER)) is left out
//! and counted in [`ParseReport::invalid_context_windows`], although the Hub accepts any positive
//! `u64`; the catalog contract allows only JSON-safe integers.
//!
//! **Input size.** The parser holds every file and its parsed JSON in memory, and
//! [`ParseReport::skipped_rows`] grows with the input, so callers MUST cap each file before
//! parsing (the Hub caps model files at 1 MiB, `MODEL_FILE_MAX_BYTES` in
//! `crates/hub/src/discovery.rs`). A synthetic 165 MB file of 1M rows peaked at 2.8 GB RSS.
//!
//! **Efforts.** Muse lists variants alphabetically, so known tiers are put in the CLI's order
//! (`MUSE_REASONING_EFFORTS` in `crates/wire/src/vendor_adapter.rs`: none, minimal, low, medium,
//! high, xhigh, max, ultra) and unknown tiers follow in file order. `none` and `ultra` are not
//! offered (owner decision D-c), though a launch still accepts them. The files name no default
//! effort, so `default_effort` is `None`; `effort_required` is `false`.
//!
//! The files carry no fetch time, so [`ParsedCatalog::fetched_at`] is `None`; the caller uses the
//! file modification time.
//!
//! **The adapter** ([`MuseCatalogAdapter`]) reads the `*.json` files of
//! `<data>/muse/model-catalog`, where `<data>` is `$XDG_DATA_HOME` when it is set to an absolute
//! path, else `<home>/.local/share` (the XDG default; a relative or empty value is ignored, as
//! the XDG specification says). An explicit `$XDG_DATA_HOME` can be outside the home directory:
//! the user set it, and the Muse CLI writes its catalog there. The catalog directory must then
//! resolve under `$XDG_DATA_HOME`. The variable is read only through [`CatalogContext::var`];
//! a Hub with a home override gives no variables, so it reads `<home>/.local/share`.
//!
//! **Default model.** A launch with no model sends `MUSE_DEFAULT_MODEL` (`muse-wonder-full-1.0`,
//! `crates/wire/src/vendor_adapter.rs`). So the catalog marks that model as the default when it
//! lists it, and clears the files' own `is_default` flags. When the list does not have that
//! model, no model is the default. Because no cache flag is used, the log line does not count a
//! second cache flag (`extra_default_models` is zero) or the cleared flags.
//!
//! **Unusable entries.** The reader ([`read_cache_dir`]) skips and counts, and never reads
//! through, a linked `*.json` entry, a FIFO, device or socket, a `*.json` directory, a file past
//! 1 MiB or past the 4 MiB budget, and entries past the first 64 names (byte order). The counts
//! are logged; one bad entry never disables the whole catalog.

use std::time::SystemTime;

use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, ModelOption, Provenance,
    VendorAdapterError, VendorCatalog,
};
use serde_json::Value;

use crate::catalog_common::{
    CacheRoot, ReportSource, cache_provenance, log_parse_report, permission_modes_for,
    read_cache_dir,
};
use crate::catalog_parse::{
    ModelList, ParseError, ParseReport, ParsedCatalog, SkipReason, SkippedFile, SkippedRow,
    context_window, efforts, label, parse_json, row_id,
};

/// The model a Muse launch sends when no model is chosen: `MUSE_DEFAULT_MODEL` in
/// `crates/wire/src/vendor_adapter.rs`. This crate does not depend on `fl-wire`; the composition
/// test in `fl-cli` (`cmd::agent::tests`) checks that the two are equal.
pub(crate) const MUSE_DEFAULT_MODEL: &str = "muse-wonder-full-1.0";

/// Muse models FerroDeck (`MUSE_MODEL_OPTIONS` in `ChatPane.tsx`) and the Hub
/// (`MUSE_CATALOG_MODELS` in `crates/wire/src/vendor_adapter.rs`) offer today, in that order.
const MUSE_BUILT_IN_MODELS: [&str; 3] = [MUSE_DEFAULT_MODEL, "muse-wonder-1.0", "muse-spark-1.3"];

/// The efforts FerroDeck offers every model today (`THINKING_LEVEL_OPTIONS` in
/// `AgentSettingsModal.tsx`). A launch sends no effort unless the user chooses one. The
/// composition test in `fl-cli` checks that a launch accepts each of them and none is withheld.
pub const MUSE_BUILT_IN_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// The environment variable that names the XDG data directory.
const XDG_DATA_HOME: &str = "XDG_DATA_HOME";

/// The catalog directory under the XDG data directory.
const MUSE_CATALOG_DIR: &str = "muse/model-catalog";

/// The XDG data directory under the home directory when `$XDG_DATA_HOME` is not used.
const DEFAULT_DATA_DIR: &str = ".local/share";

/// At most this many JSON files are read. The CLI writes one file for each provider profile.
pub(crate) const MAX_CATALOG_FILES: usize = 64;

/// At most this many bytes are read from all the JSON files together (each file is also capped
/// at 1 MiB, as the Hub's discovery caps it).
pub(crate) const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;

/// The Muse [`Catalog`]: models and efforts from the CLI's model-catalog files, else built in.
///
/// Permission postures and presets are always built in ([`permission_modes_for`]: Muse has no
/// `plan`; `crate::catalog_common::default_presets`). The
/// cache answer has no maximum age and is observed at the newest modification time of the files
/// read. [`Catalog::reads_vendor_files`] is `true`, so the Hub reads the files again about every
/// 30 s.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MuseCatalogAdapter;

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
        let models = MUSE_BUILT_IN_MODELS
            .into_iter()
            .map(|id| ModelOption {
                id: id.to_owned(),
                label: None,
                is_default: false,
                efforts: crate::catalog_common::efforts(&MUSE_BUILT_IN_EFFORTS),
                default_effort: None,
                effort_required: false,
                context_window: None,
                selectable_windows: Vec::new(),
            })
            .collect();
        muse_catalog(models, Provenance::built_in())
    }

    /// The `*.json` files of the Muse model-catalog directory, parsed by
    /// [`parse_muse_catalog_files`]. No home, a missing directory, a directory with no usable
    /// JSON file (none, or every entry skipped by the reader), or files with no visible model
    /// give [`Catalog::built_in`]. When every file read is unusable, the answer is a `Protocol`
    /// error with fixed text: no file name or content is put in an error. What the reader and
    /// the parser left out is logged as counts ([`log_parse_report`]).
    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let (catalog, report) = self.catalog_with_report(cx)?;
        if let Some(report) = report {
            log_parse_report(self.vendor_id(), &report, ReportSource::CacheFile);
        }
        Ok(catalog)
    }

    /// The CLI writes and rewrites its model-catalog files at any time.
    fn reads_vendor_files(&self) -> bool {
        true
    }
}

impl MuseCatalogAdapter {
    /// [`Catalog::catalog`] with the report to log: `None` when no directory was read (no home
    /// or a missing directory), so the log state is not touched.
    ///
    /// The report's `unread_files` and `refused_files` are the reader's counts
    /// ([`CacheDir`](crate::catalog_common::CacheDir)). Its `extra_default_models` is always
    /// zero: [`muse_catalog`] replaces every `is_default` flag of the files with the launch
    /// default ([`MUSE_DEFAULT_MODEL`]), so a second cache flag changes nothing and is not
    /// reported as a fault (nor are the cleared flags counted, as hidden rows are not).
    fn catalog_with_report(
        &self,
        cx: &CatalogContext<'_>,
    ) -> Result<(VendorCatalog, Option<ParseReport>), VendorAdapterError> {
        let vendor = self.vendor_id();
        let setting = cx.var(XDG_DATA_HOME).map(std::path::PathBuf::from);
        let (root, rel_dir, shown) = match setting.as_deref() {
            Some(path) if path.is_absolute() => (
                CacheRoot::Setting {
                    name: "$XDG_DATA_HOME",
                    path,
                },
                MUSE_CATALOG_DIR.to_owned(),
                format!("$XDG_DATA_HOME/{MUSE_CATALOG_DIR}"),
            ),
            _ => (
                CacheRoot::Home,
                format!("{DEFAULT_DATA_DIR}/{MUSE_CATALOG_DIR}"),
                format!("~/{DEFAULT_DATA_DIR}/{MUSE_CATALOG_DIR}"),
            ),
        };
        let Some(dir) = read_cache_dir(
            cx,
            vendor,
            root,
            &rel_dir,
            MAX_CATALOG_FILES,
            MAX_CATALOG_BYTES,
        )?
        else {
            return Ok((self.built_in(), None));
        };
        let files = dir.files;
        if files.is_empty() {
            let report = ParseReport {
                unread_files: dir.unread,
                refused_files: dir.refused,
                ..ParseReport::default()
            };
            return Ok((self.built_in(), Some(report)));
        }
        let protocol = |problem: String| VendorAdapterError::Protocol {
            vendor: vendor.to_owned(),
            reason: format!("muse model catalog `{shown}` {problem}"),
        };
        let inputs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|file| (file.name.as_str(), file.bytes.as_slice()))
            .collect();
        let mut parsed = parse_muse_catalog_files(&inputs).map_err(|error| {
            protocol(
                match error {
                    ParseError::InvalidJson(_) => {
                        "has no usable file; the first file is not valid JSON"
                    }
                    ParseError::WrongShape(_) => {
                        "has no usable file; the first file has the wrong shape"
                    }
                }
                .to_owned(),
            )
        })?;
        // `muse_catalog` replaces the files' own default flags, so a second flag is not a
        // problem and is not reported.
        parsed.report.extra_default_models = 0;
        parsed.report.unread_files = dir.unread;
        parsed.report.refused_files = dir.refused;
        if parsed.models.is_empty() {
            return Ok((self.built_in(), Some(parsed.report)));
        }
        let observed_at: Option<SystemTime> = files.iter().filter_map(|file| file.modified).max();
        let catalog = muse_catalog(parsed.models, cache_provenance(observed_at, None));
        // The parser only gives valid models; this guards that promise without echoing ids.
        catalog
            .validate()
            .map_err(|_| protocol("gives an invalid catalog".to_owned()))?;
        Ok((catalog, Some(parsed.report)))
    }
}

/// A Muse catalog of `models` with the launch default ([`MUSE_DEFAULT_MODEL`]) as the only
/// default model, when it is listed.
fn muse_catalog(mut models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    for model in &mut models {
        model.is_default = model.id == MUSE_DEFAULT_MODEL;
    }
    VendorCatalog {
        models,
        models_source,
        permission_modes: permission_modes_for(Vendor::Muse),
        permission_presets: crate::catalog_common::default_presets(Vendor::Muse),
        permission_source: Provenance::built_in(),
    }
}

/// Muse effort tiers in the order the CLI accepts them: `MUSE_REASONING_EFFORTS` in
/// `crates/wire/src/vendor_adapter.rs`. This crate does not depend on `fl-wire`; the
/// composition test in `fl-cli` (`cmd::agent::tests`) checks that the two are equal.
pub const TIER_ORDER: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Tiers a launch accepts but the catalog does not offer (owner decision D-c). The composition
/// test in `fl-cli` checks that a launch accepts each of them.
pub const WITHHELD_TIERS: [&str; 2] = ["none", "ultra"];

/// Parse the Muse model-catalog files given as `(file name, bytes)`. See the module
/// documentation for the merge and filter rules.
pub(crate) fn parse_muse_catalog_files(
    files: &[(&str, &[u8])],
) -> Result<ParsedCatalog, ParseError> {
    let mut files: Vec<&(&str, &[u8])> = files.iter().collect();
    files.sort_by(|a, b| a.0.cmp(b.0));

    let mut report = ParseReport::default();
    let mut list = ModelList::default();
    let mut first_error = None;
    let mut any_usable = false;
    for &&(name, bytes) in &files {
        let rows = match file_rows(bytes) {
            Ok(rows) => rows,
            Err(error) => {
                first_error.get_or_insert_with(|| error.clone());
                report.skipped_files.push(SkippedFile {
                    name: name.to_owned(),
                    error,
                });
                continue;
            }
        };
        any_usable = true;
        for (index, row) in rows.iter().enumerate() {
            let skip = |reason| SkippedRow {
                file: Some(name.to_owned()),
                index,
                reason,
            };
            let Some(row) = row.as_object() else {
                report.skipped_rows.push(skip(SkipReason::NotAnObject));
                continue;
            };
            if row.get("visibility").and_then(Value::as_str) != Some("visible") {
                report.hidden_rows += 1;
                continue;
            }
            let id = match row_id(row.get("model_id")) {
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
                // The Hub takes the first positive limit for an id, not the winning row's.
                if first.context_window.is_none() {
                    first.context_window = context_window(row.get("context_limit"), &mut report);
                }
                report.skipped_rows.push(skip(SkipReason::DuplicateId(id)));
                continue;
            }
            let model = ModelOption {
                id,
                label: label(row.get("display_label"), &mut report),
                is_default: row.get("is_default").and_then(Value::as_bool) == Some(true),
                efforts: efforts(
                    offered_tiers(row.get("reasoning_effort_variants")),
                    &mut report,
                ),
                default_effort: None,
                effort_required: false,
                context_window: context_window(row.get("context_limit"), &mut report),
                selectable_windows: Vec::new(),
            };
            list.push(model, &mut report);
        }
    }
    if let Some(error) = first_error.filter(|_| !any_usable) {
        return Err(error);
    }
    Ok(ParsedCatalog {
        models: list.finish(&mut report),
        fetched_at: None,
        report,
    })
}

/// The `rows` array of one catalog file.
fn file_rows(bytes: &[u8]) -> Result<Vec<Value>, ParseError> {
    match parse_json(bytes)? {
        Value::Object(mut root) => match root.remove("rows") {
            Some(Value::Array(rows)) => Ok(rows),
            _ => Err(ParseError::WrongShape("`rows` is missing or not an array")),
        },
        _ => Err(ParseError::WrongShape("the top level is not a JSON object")),
    }
}

/// Ids the owner hides: image and asset generators (`assetgen-` prefix) and contributor variants
/// (`-contributor` suffix). `id` is already trimmed; the match ignores ASCII case.
fn is_hidden_id(id: &str) -> bool {
    const PREFIX: &str = "assetgen-";
    const SUFFIX: &str = "-contributor";
    let bytes = id.as_bytes();
    let starts = bytes
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX.as_bytes()));
    let ends = bytes
        .len()
        .checked_sub(SUFFIX.len())
        .is_some_and(|at| bytes[at..].eq_ignore_ascii_case(SUFFIX.as_bytes()));
    starts || ends
}

/// The effort candidates of `reasoning_effort_variants` (`[{"tier": …}]` or bare strings) in
/// display order, without the withheld tiers. Tiers are lowercased (ASCII), as a launch
/// lowercases them (`normalize_muse_reasoning_effort` in `crates/wire/src/vendor_adapter.rs`).
/// A `null` or missing list is no efforts.
fn offered_tiers(variants: Option<&Value>) -> Vec<Option<String>> {
    let mut tiers: Vec<Option<String>> = variants
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|v| {
            v.as_str()
                .or_else(|| v.get("tier").and_then(Value::as_str))
                .map(|t| t.trim().to_ascii_lowercase())
        })
        .filter(|t| !t.as_deref().is_some_and(|t| WITHHELD_TIERS.contains(&t)))
        .collect();
    // Stable: unknown tiers (and unusable entries) keep their file order after the known ones.
    tiers.sort_by_key(|t| {
        t.as_deref()
            .and_then(|t| TIER_ORDER.iter().position(|&known| known == t))
            .unwrap_or(TIER_ORDER.len())
    });
    tiers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_parse::test_support::{assert_valid, efforts};
    use fl_core::vendor_adapter::MAX_MODELS;
    use serde_json::error::Category;
    use serde_json::json;

    const META: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/muse/10-meta.json"
    ));
    const EXTRA: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/muse/20-extra.json"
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

    fn expected_models() -> Vec<ModelOption> {
        let ordered = ["minimal", "low", "medium", "high", "xhigh", "max"];
        vec![
            ModelOption {
                is_default: true,
                efforts: efforts(&ordered),
                context_window: Some(1_000_000),
                ..model("muse-alpha-2", Some("Muse Alpha"))
            },
            // `reasoning_effort_variants` and `context_limit` are null; the window comes from
            // the visible duplicate row in the second file (the label and efforts do not).
            ModelOption {
                context_window: Some(128_000),
                ..model("muse-beta-1", Some("muse-beta-1"))
            },
            ModelOption {
                // A second default loses its flag; the unknown tier follows the known ones and
                // the repeated `low` is dropped; the 0 limit is dropped, and the second file's
                // limit for this id is on a hidden row, so it is not used.
                efforts: efforts(&["low", "medium", "experimental"]),
                ..model("muse-gamma-1", Some("Muse Gamma"))
            },
            // From the second file: no display_label, and only withheld tiers.
            ModelOption {
                context_window: Some(500_000),
                ..model("muse-delta-1", None)
            },
        ]
    }

    #[test]
    fn fixtures_merge_in_file_name_order_and_hide_owner_rows() {
        // Given out of order: the parser sorts by name.
        let parsed =
            parse_muse_catalog_files(&[("20-extra.json", EXTRA), ("10-meta.json", META)]).unwrap();
        assert_eq!(parsed.models, expected_models());
        assert_eq!(parsed.fetched_at, None);

        let report = &parsed.report;
        // 10-meta: assetgen (hidden), assetgen (visible), contributor (visible), image (hidden).
        // 20-extra: a row with no visibility, and the hidden muse-gamma-1 row.
        assert_eq!(report.hidden_rows, 6);
        assert_eq!(
            report.skipped_rows,
            vec![
                SkippedRow {
                    file: Some("20-extra.json".into()),
                    index: 0,
                    reason: SkipReason::DuplicateId("muse-alpha-2".into()),
                },
                SkippedRow {
                    file: Some("20-extra.json".into()),
                    index: 2,
                    reason: SkipReason::MissingId,
                },
                SkippedRow {
                    file: Some("20-extra.json".into()),
                    index: 4,
                    reason: SkipReason::DuplicateId("muse-beta-1".into()),
                },
            ]
        );
        assert_eq!(report.extra_default_models, 1);
        assert_eq!(report.skipped_efforts, 1, "the repeated `low`");
        assert_eq!(report.invalid_context_windows, 1);
        assert!(report.skipped_files.is_empty());
        assert_valid(parsed.models, None);
    }

    #[test]
    fn withheld_and_hidden_entries_never_appear() {
        let parsed =
            parse_muse_catalog_files(&[("10-meta.json", META), ("20-extra.json", EXTRA)]).unwrap();
        for model in &parsed.models {
            assert!(!model.id.starts_with("assetgen-"), "{}", model.id);
            assert!(!model.id.ends_with("-contributor"), "{}", model.id);
            assert_ne!(model.id, "muse-image-9");
            for effort in &model.efforts {
                assert!(
                    !["none", "ultra"].contains(&effort.id.as_str()),
                    "{}",
                    model.id
                );
            }
        }
    }

    #[test]
    fn owner_hide_rule_needs_the_dash_and_ignores_ascii_case() {
        let ids = [
            // Hidden: the exact prefix or suffix, in any ASCII case, after trimming.
            "assetgen-foo",
            "Assetgen-x",
            "ASSETGEN-y",
            " assetgen-padded ",
            "foo-contributor",
            "X-Contributor",
            "bar-CONTRIBUTOR ",
            // Visible near misses: no dash, the word elsewhere, or the bare word.
            "assetgenx-1",
            "assetgen1",
            "assetgen",
            "muse-contributor-alpha",
            "contributor",
            "contributor-x",
            "fooassetgen-1",
            "foocontributor",
        ];
        let rows: Vec<Value> = ids
            .iter()
            .map(|id| json!({"model_id": id, "visibility": "visible"}))
            .collect();
        let bytes = json!({ "rows": rows }).to_string();
        let parsed = parse_muse_catalog_files(&[("a.json", bytes.as_bytes())]).unwrap();
        let visible: Vec<&str> = parsed.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            visible,
            [
                "assetgenx-1",
                "assetgen1",
                "assetgen",
                "muse-contributor-alpha",
                "contributor",
                "contributor-x",
                "fooassetgen-1",
                "foocontributor",
            ]
        );
        assert_eq!(parsed.report.hidden_rows, 7);
        assert!(parsed.report.skipped_rows.is_empty());
    }

    #[test]
    fn duplicate_ids_match_after_trimming_and_by_case() {
        let bytes = json!({"rows": [
            {"model_id": "Muse-A", "visibility": "visible"},
            {"model_id": " Muse-A ", "visibility": "visible"},
            {"model_id": "muse-a", "visibility": "visible"},
        ]})
        .to_string();
        let parsed = parse_muse_catalog_files(&[("a.json", bytes.as_bytes())]).unwrap();
        let ids: Vec<&str> = parsed.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["Muse-A", "muse-a"]);
        assert_eq!(
            parsed.report.skipped_rows,
            vec![SkippedRow {
                file: Some("a.json".into()),
                index: 1,
                reason: SkipReason::DuplicateId("Muse-A".into()),
            }]
        );
    }

    #[test]
    fn context_window_is_the_first_positive_limit_for_the_id() {
        let row = |label: &str, visibility: &str, limit: Value| {
            json!({
                "model_id": "m",
                "display_label": label,
                "visibility": visibility,
                "context_limit": limit,
            })
        };
        let first = json!({"rows": [row("First", "visible", json!(null))]}).to_string();
        let second = json!({"rows": [
            row("Zero", "visible", json!(0)),
            row("Hidden", "hidden", json!(32_000)),
            row("Second", "visible", json!(64_000)),
            row("Third", "visible", json!(96_000)),
        ]})
        .to_string();
        let parsed = parse_muse_catalog_files(&[
            ("b.json", second.as_bytes()),
            ("a.json", first.as_bytes()),
        ])
        .unwrap();
        assert_eq!(
            parsed.models,
            vec![ModelOption {
                context_window: Some(64_000),
                ..model("m", Some("First"))
            }]
        );
        assert_eq!(parsed.report.invalid_context_windows, 1, "the 0 limit");
    }

    #[test]
    fn tiers_are_lowercased_before_filtering_ordering_and_dedup() {
        let bytes = json!({"rows": [{
            "model_id": "m",
            "visibility": "visible",
            "reasoning_effort_variants": [
                {"tier": "Ultra"},
                {"tier": "NONE"},
                {"tier": "High"},
                {"tier": "low"},
                {"tier": "high"},
                {"tier": " Medium "},
            ],
        }]})
        .to_string();
        let parsed = parse_muse_catalog_files(&[("a.json", bytes.as_bytes())]).unwrap();
        assert_eq!(
            parsed.models[0].efforts,
            efforts(&["low", "medium", "high"])
        );
        assert_eq!(parsed.report.skipped_efforts, 1, "the repeated `high`");
    }

    #[test]
    fn a_bad_file_is_skipped_while_another_is_usable() {
        let parsed = parse_muse_catalog_files(&[
            ("00-broken.json", b"{ nope"),
            ("05-array.json", b"[]"),
            ("10-meta.json", META),
        ])
        .unwrap();
        assert_eq!(parsed.models.len(), 3);
        let skipped: Vec<_> = parsed
            .report
            .skipped_files
            .iter()
            .map(|f| {
                (
                    f.name.as_str(),
                    f.error == ParseError::InvalidJson(Category::Syntax),
                )
            })
            .collect();
        assert_eq!(
            skipped,
            vec![("00-broken.json", true), ("05-array.json", false)]
        );
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert_eq!(
            parse_muse_catalog_files(&[("a.json", b"{\"rows\": [")]).err(),
            Some(ParseError::InvalidJson(Category::Eof))
        );
        let error =
            parse_muse_catalog_files(&[("a.json", b"{\"rows\": [\"TOPSECRET\" x]}")]).unwrap_err();
        assert_eq!(error, ParseError::InvalidJson(Category::Syntax));
        assert!(!error.to_string().contains("TOPSECRET"), "{error}");
    }

    #[test]
    fn wrong_shape_is_an_error() {
        for bytes in [
            &b"[]"[..],
            b"{}",
            b"{\"rows\": {}}",
            b"{\"rows\": null}",
            b"7",
        ] {
            assert!(
                matches!(
                    parse_muse_catalog_files(&[("a.json", bytes)]),
                    Err(ParseError::WrongShape(_))
                ),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
        // Every file bad: the first by name decides the error.
        assert!(matches!(
            parse_muse_catalog_files(&[("b.json", b"{ nope"), ("a.json", b"[]")]),
            Err(ParseError::WrongShape(_))
        ));
    }

    #[test]
    fn no_files_is_an_empty_catalog() {
        assert_eq!(
            parse_muse_catalog_files(&[]).unwrap(),
            ParsedCatalog::default()
        );
    }

    #[test]
    fn over_limit_input_is_truncated_and_still_validates() {
        let mut rows = vec![json!({"model_id": "x".repeat(129), "visibility": "visible"})];
        rows.extend((0..300).map(|i| {
            json!({
                "model_id": format!("m{i:03}"),
                "visibility": "visible",
                // Only the last model past the limit is a default; it is cut.
                "is_default": i == 299,
                "reasoning_effort_variants": (0..40).map(|t| json!({"tier": format!("t{t}")})).collect::<Vec<_>>(),
            })
        }));
        let bytes = json!({"rows": rows}).to_string();
        let parsed = parse_muse_catalog_files(&[("a.json", bytes.as_bytes())]).unwrap();
        assert_eq!(parsed.models.len(), MAX_MODELS);
        assert_eq!(parsed.models[255].id, "m255");
        assert!(parsed.models.iter().all(|m| !m.is_default));
        assert!(parsed.models.iter().all(|m| m.efforts.len() == 32));
        assert_eq!(parsed.report.truncated_models, 300 - MAX_MODELS);
        assert_eq!(
            parsed.report.skipped_rows[0].reason,
            SkipReason::IdTooLong { len: 129 }
        );
        assert_valid(parsed.models, None);
    }

    /// `validate()` refuses control characters, so a row whose id has one is skipped, a tier
    /// with one is left out and a label with one is dropped; the rest still validates.
    #[test]
    fn control_characters_are_left_out() {
        let bytes = json!({"rows": [
            {"model_id": "muse-\u{9b}x", "visibility": "visible"},
            {"model_id": "muse-a", "visibility": "visible", "display_label": "Muse\u{1b}A",
             "reasoning_effort_variants": [{"tier": "low"}, {"tier": "hi\u{7f}gh"}]},
        ]})
        .to_string();
        let parsed = parse_muse_catalog_files(&[("a.json", bytes.as_bytes())]).unwrap();
        assert_eq!(
            parsed.models,
            vec![ModelOption {
                efforts: efforts(&["low"]),
                ..model("muse-a", None)
            }]
        );
        assert_eq!(
            parsed.report.skipped_rows,
            vec![SkippedRow {
                file: Some("a.json".into()),
                index: 0,
                reason: SkipReason::ControlCharacter,
            }]
        );
        assert_eq!(parsed.report.control_character_labels, 1);
        assert_eq!(parsed.report.skipped_efforts, 1);
        assert_valid(parsed.models, None);
    }

    // --- The adapter's report ------------------------------------------------------------

    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use crate::catalog_common::{parse_report_log_line, report_summary};

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    /// The default catalog directory under `home`, created.
    fn catalog_dir(home: &Path) -> std::path::PathBuf {
        let dir = home.join(DEFAULT_DATA_DIR).join(MUSE_CATALOG_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The adapter's catalog, its report, and the log line that report gives on a first read.
    fn read(home: &Path) -> (VendorCatalog, ParseReport, Option<String>) {
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home), &no_env, far);
        let (catalog, report) = MuseCatalogAdapter.catalog_with_report(&cx).unwrap();
        let report = report.expect("the directory exists, so there is a report");
        let line = parse_report_log_line(
            &Mutex::new(BTreeMap::new()),
            "muse",
            report_summary(&report),
        );
        (catalog, report, line)
    }

    /// A `*.json` directory and a file past 1 MiB are counted as unread files and logged as
    /// skipped files. Two cache default flags are not reported: the adapter replaces every
    /// cache flag with the launch default, so `extra_default_models` is zero although the parser
    /// alone counts the second flag.
    #[test]
    fn adapter_reports_unread_entries_and_no_extra_default_models() {
        let home = tempfile::tempdir().unwrap();
        let dir = catalog_dir(home.path());
        std::fs::create_dir(dir.join("old.json")).unwrap();
        let mut big = br#"{"rows": [{"model_id": "muse-big", "visibility": "visible"}]}"#.to_vec();
        big.resize(1024 * 1024 + 1, b' ');
        std::fs::write(dir.join("b.json"), &big).unwrap();
        let rows = br#"{"rows": [
            {"model_id": "muse-spark-1.3", "visibility": "visible", "is_default": true},
            {"model_id": "muse-wonder-1.0", "visibility": "visible", "is_default": true},
            {"model_id": "muse-wonder-full-1.0", "visibility": "visible"}
        ]}"#;
        std::fs::write(dir.join("c.json"), rows).unwrap();
        // The parser alone drops (and counts) the second cache flag.
        let parsed = parse_muse_catalog_files(&[("c.json", rows)]).unwrap();
        assert_eq!(parsed.report.extra_default_models, 1);

        let (catalog, report, line) = read(home.path());
        let defaults: Vec<&str> = catalog
            .models
            .iter()
            .filter(|m| m.is_default)
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(defaults, [MUSE_DEFAULT_MODEL]);
        assert_eq!(report.unread_files, 2);
        assert_eq!(report.refused_files, 0);
        assert_eq!(report.extra_default_models, 0);
        assert_eq!(report_summary(&report).as_deref(), Some("2 skipped files"));
        let line = line.unwrap();
        assert!(line.ends_with("entries: 2 skipped files"), "{line}");
        assert!(!line.contains("default"), "{line}");
    }

    /// A linked file (never read) and a FIFO (never opened) are counted as refused; JSON entries
    /// past the 64-file cap (by byte order) are counted as unread. The catalog is still served.
    #[cfg(unix)]
    #[test]
    fn adapter_reports_refused_and_over_cap_entries() {
        use std::os::unix::ffi::OsStrExt;
        let home = tempfile::tempdir().unwrap();
        let dir = catalog_dir(home.path());
        let row =
            |id: &str| format!(r#"{{"rows": [{{"model_id": "{id}", "visibility": "visible"}}]}}"#);
        std::fs::write(dir.join("a.json"), row("muse-a")).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("x.json"), row("muse-linked")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("x.json"), dir.join("link.json")).unwrap();
        let fifo = std::ffi::CString::new(dir.join("fifo.json").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated C string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // 3 + 64 JSON entries: the 3 largest names (`z61`..`z63`) are past the cap.
        for n in 0..64 {
            std::fs::write(
                dir.join(format!("z{n:02}.json")),
                row(&format!("muse-z{n:02}")),
            )
            .unwrap();
        }

        let (catalog, report, line) = read(home.path());
        let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), 62);
        assert_eq!(ids[..2], ["muse-a", "muse-z00"]);
        assert_eq!(ids.last(), Some(&"muse-z60"));
        assert!(!ids.contains(&"muse-linked"));
        assert_eq!(report.refused_files, 2);
        assert_eq!(report.unread_files, 3);
        let line = line.unwrap();
        assert!(
            line.ends_with("entries: 3 skipped files, 2 refused links or special files"),
            "{line}"
        );

        // With only skipped entries (a link and a `*.json` directory), no file is usable: the
        // answer is built in, and both are still counted.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name() != Some("link.json".as_ref()) {
                std::fs::remove_file(path).unwrap();
            }
        }
        std::fs::create_dir(dir.join("old.json")).unwrap();
        let (catalog, report, line) = read(home.path());
        assert_eq!(catalog, MuseCatalogAdapter.built_in());
        assert_eq!((report.refused_files, report.unread_files), (1, 1));
        let line = line.unwrap();
        assert!(
            line.ends_with("entries: 1 skipped files, 1 refused links or special files"),
            "{line}"
        );
    }
}
