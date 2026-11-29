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

use crate::catalog_common::{file_provenance, permission_modes_for, read_cache_file};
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
/// keeps the answer until `?refresh=1` or a restart, and does not mark an old file stale.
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

    /// `<home>/.grok/models_cache.json`: its models whose `info.hidden` is not `true`, in file
    /// order, with `info.context_window` and the sizes in `info.context_windows`. A missing file,
    /// or one that lists no visible model, gives [`Catalog::built_in`]. A file that is not JSON,
    /// has no `models` object, or gives an invalid catalog is an error.
    ///
    /// Models keep the cache FILE order, the "vendor cache order" the owner chose for Codex.
    /// The Hub's discovery lists them in alphabetical key order today only because
    /// `serde_json` sorts object keys (the workspace does not enable `preserve_order`). A model
    /// id that the file repeats is read as discovery reads it: the last entry's data wins (see
    /// `OrderedEntries`).
    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let vendor = self.vendor_id();
        let Some((bytes, meta)) = read_cache_file(cx, vendor, GROK_MODELS_CACHE)? else {
            return Ok(self.built_in());
        };
        let protocol = |reason: String| VendorAdapterError::Protocol {
            vendor: vendor.to_owned(),
            reason,
        };
        let cache: GrokModelsCache = serde_json::from_slice(&bytes).map_err(|error| {
            protocol(format!("`~/{GROK_MODELS_CACHE}` is not readable: {error}"))
        })?;
        let models: Vec<ModelOption> = cache
            .models
            .0
            .into_iter()
            .filter(|(_, entry)| {
                entry.pointer("/info/hidden").and_then(Value::as_bool) != Some(true)
            })
            .map(|(id, entry)| {
                let (window, offered) = grok_windows(&entry);
                grok_model(id, window, offered)
            })
            .collect();
        if models.is_empty() {
            return Ok(self.built_in());
        }
        let catalog = grok_catalog(models, file_provenance(&meta, None));
        catalog.validate().map_err(|error| {
            protocol(format!(
                "`~/{GROK_MODELS_CACHE}` gives an invalid catalog: {error}"
            ))
        })?;
        Ok(catalog)
    }
}

fn grok_catalog(models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    VendorCatalog {
        models,
        models_source,
        permission_modes: permission_modes_for(Vendor::Grok),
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

/// A model's positive `info.context_window`, and the sizes a launch may choose: its positive
/// `info.context_windows` together with that window, ascending and without repeats. This is the
/// set the Hub accepts as a Grok context window.
fn grok_windows(entry: &Value) -> (Option<u64>, Vec<u64>) {
    let info = entry.get("info");
    let window = info
        .and_then(|info| info.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let mut offered: Vec<u64> = info
        .and_then(|info| info.get("context_windows"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    offered.extend(window);
    offered.retain(|&n| n > 0);
    offered.sort_unstable();
    offered.dedup();
    (window, offered)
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
