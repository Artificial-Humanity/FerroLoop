//! How the Hub checks a thinking level (effort) for a vendor and model (#635, FerroHost phase 2).
//!
//! In this phase the vendor catalog only widens what the Hub accepts. An effort that the Hub
//! accepted before this check still passes; the refusals still come from the vendor's CLI
//! adapter. [`check_effort_for`] is the one rule for the live model switch
//! (`POST /api/v1/sessions/:id/model`), spin-up and remodel ([`EffortPath`]):
//!
//! 1. The Hub trims the effort and makes it ASCII lowercase. The result must be a plain token
//!    (letters, digits, `.`, `_` or `-`; at most 64 characters). A different value is refused.
//! 2. Spin-up and remodel ([`EffortPath::Launch`]) accept the effort when a cached catalog lists
//!    the model with that effort, or when the vendor's CLI adapter accepts it
//!    (`check_thinking_level`, the rule before this check). When both say no, the refusal is the
//!    adapter's message, as before. A vendor with no CLI adapter takes no effort, as before
//!    (nothing applies it at launch).
//! 3. The live switch ([`EffortPath::LiveSwitch`]) accepts the effort when a cached catalog lists
//!    the model with that effort, or the CLI adapter accepts it, or it is `low`, `medium` or
//!    `high` (the fixed list the switch used before). When all three say no, the refusal lists
//!    the catalog's efforts for a listed model (and the three fixed ones), else it is the old
//!    text. A route with no CLI adapter (a webhook, for example) keeps any plain token: the
//!    switch only records the effort there as an override.
//!
//! The check reads only what [`CatalogCache`] already holds ([`CatalogCache::peek`]). It never
//! calls a catalog adapter, never starts a refresh and never waits for one. The cache fills when
//! a client reads `GET /api/v1/vendors/{id}/catalog`.
//!
//! A request with no effort is not checked here. Each caller keeps its own rule for that case:
//! the catalog's `effort_required` does not make a request without an effort fail.
//!
//! Changes from the checks before this rule:
//!
//! * Spin-up and remodel accept an effort that a cached catalog lists for the model, also when
//!   the CLI adapter refuses it.
//! * The live switch accepts an effort that the catalog or the CLI adapter accepts, for example
//!   `xhigh` or `max`. Before, only `low`, `medium` and `high` passed. A route with no CLI
//!   adapter keeps any plain token.
//! * Spin-up and remodel store the effort trimmed and in ASCII lowercase, also when the
//!   catalog spells it in another case. Before, they stored it trimmed, in the case the request
//!   gave.
//!
//! The restore of a failed remodel uses the same check as spin-up ([`EffortPath::Launch`], with
//! the catalog): the catalog only adds efforts, so a session that started on an effort only the
//! catalog lists comes back too.

use fl_core::vendor_adapter::VendorCatalog;

use crate::vendors_api::CatalogCache;

/// Which request checks the effort: this sets what [`check_effort_for`] does when the catalog
/// does not accept the effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffortPath {
    /// Spin-up and remodel: the vendor's CLI adapter decides; no CLI adapter, no effort.
    Launch,
    /// The live model switch: the CLI adapter, or the fixed list [`LIVE_SWITCH_EFFORTS`]; a
    /// route with no CLI adapter keeps the effort (the switch only records it).
    LiveSwitch,
}

/// The efforts the live switch accepted for every vendor and model before the catalog check.
// P7: remove this list (and its use in `check_effort_for`) when FerroDeck's effort menus come
// from the vendor catalog instead of a fixed `low`, `medium`, `high` for every vendor.
pub(crate) const LIVE_SWITCH_EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// Why an effort that is not a plain token is refused.
pub(crate) const EFFORT_SYNTAX: &str =
    "must be letters, digits, '.', '_' or '-' (at most 64 characters)";

/// `raw` trimmed and ASCII lowercase, when it is a plain token. `Err` is [`EFFORT_SYNTAX`].
pub(crate) fn normalize_effort(raw: &str) -> Result<String, String> {
    let effort = raw.trim().to_ascii_lowercase();
    if fl_wire::vendor_adapter::is_plain_model_id(&effort) {
        Ok(effort)
    } else {
        Err(EFFORT_SYNTAX.to_string())
    }
}

/// Check `raw` as the effort of `model` on `vendor` for `path` (see the module documentation).
/// `catalogs` is `None` where the Hub has no catalog cache (a direct CLI operation); then the
/// rule before the catalog applies. `Ok` is the effort to store and pass to the vendor: always
/// the trimmed, ASCII lowercase effort, also when the catalog spells it in another case. `Err`
/// is a message for the operator, without a field name.
pub(crate) fn check_effort_for(
    catalogs: Option<&CatalogCache>,
    vendor: &str,
    model: Option<&str>,
    raw: &str,
    path: EffortPath,
) -> Result<String, String> {
    let effort = normalize_effort(raw)?;
    let Some(adapter) = fl_wire::vendor_adapter::lookup_vendor_cli_adapter(vendor) else {
        return match path {
            EffortPath::Launch => Err(format!(
                "vendor `{vendor}` does not support thinking_level; omit it"
            )),
            EffortPath::LiveSwitch => Ok(effort),
        };
    };
    let listed =
        model.and_then(|model| catalogs?.peek(vendor, |catalog| model_efforts(catalog, model))?);
    if let Some((_, allowed)) = &listed
        && allowed.iter().any(|id| id.eq_ignore_ascii_case(&effort))
    {
        return Ok(effort);
    }
    let refused = match adapter.check_thinking_level(model, &effort) {
        Ok(()) => return Ok(effort),
        Err(refused) => refused,
    };
    match path {
        EffortPath::Launch => Err(refused),
        EffortPath::LiveSwitch if LIVE_SWITCH_EFFORTS.contains(&effort.as_str()) => Ok(effort),
        EffortPath::LiveSwitch => Err(match listed {
            Some((model_id, mut allowed)) => {
                for fixed in LIVE_SWITCH_EFFORTS {
                    if !allowed.iter().any(|id| id.eq_ignore_ascii_case(fixed)) {
                        allowed.push(fixed.to_string());
                    }
                }
                not_offered(&effort, &model_id, &allowed)
            }
            None => format!("must be one of {}", LIVE_SWITCH_EFFORTS.join(", ")),
        }),
    }
}

/// The live switch's refusal when the catalog lists `model_id` but not `effort`: the efforts
/// the switch accepts for the model, in catalog order.
pub(crate) fn not_offered(effort: &str, model_id: &str, allowed: &[String]) -> String {
    format!(
        "`{effort}` is not an effort of model `{model_id}`; allowed: {}",
        allowed.join(", ")
    )
}

/// The catalog's id and effort ids for `model`, when the catalog lists it. A trailing
/// context-window tag (`[1m]`) is not part of the catalog id. An exact id match comes first,
/// then an ASCII case-insensitive one.
fn model_efforts(catalog: &VendorCatalog, model: &str) -> Option<(String, Vec<String>)> {
    let model = model.trim();
    let base = fl_wire::vendor_adapter::split_window_tag(model).map_or(model, |(base, _)| base);
    let found = catalog.models.iter().find(|m| m.id == base).or_else(|| {
        catalog
            .models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(base))
    })?;
    Some((
        found.id.clone(),
        found.efforts.iter().map(|e| e.id.clone()).collect(),
    ))
}

/// A catalog of `models`, each with its effort ids, for tests in other modules.
#[cfg(test)]
pub(crate) fn test_catalog(models: &[(&str, &[&str])]) -> VendorCatalog {
    use fl_core::vendor_adapter::{EffortOption, ModelOption, Provenance};
    let catalog = VendorCatalog {
        models: models
            .iter()
            .map(|(id, efforts)| ModelOption {
                id: (*id).into(),
                label: None,
                is_default: false,
                efforts: efforts
                    .iter()
                    .map(|id| EffortOption {
                        id: (*id).into(),
                        label: None,
                    })
                    .collect(),
                default_effort: None,
                effort_required: false,
                context_window: None,
                selectable_windows: Vec::new(),
            })
            .collect(),
        models_source: Provenance::built_in(),
        permission_modes: Vec::new(),
        permission_source: Provenance::built_in(),
    };
    catalog.validate().expect("a valid test catalog");
    catalog
}

/// A cache that holds `test_catalog(models)` for `vendor`.
#[cfg(test)]
pub(crate) fn test_cache(vendor: &str, models: &[(&str, &[&str])]) -> CatalogCache {
    let cache = CatalogCache::default();
    cache.seed(vendor, test_catalog(models), crate::vendors_api::At::now());
    cache
}

#[cfg(test)]
#[path = "effort_check_tests.rs"]
mod tests;
