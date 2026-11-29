//! How the live model switch (`POST /api/v1/sessions/:id/model`) checks a thinking level
//! (effort) against the vendor catalog (#635, FerroHost phase 2).
//!
//! This phase fixes one defect: Agent Settings offers an effort such as `xhigh` from the vendor
//! catalog, and the live switch refused it. Spin-up, remodel and the restore of a failed remodel
//! do not use this module: the vendor's CLI adapter (`check_thinking_level`) decides there, as
//! before.
//!
//! The rule of the live switch:
//!
//! 1. The Hub trims the effort and makes it ASCII lowercase ([`normalize_live_effort`], before
//!    the session lookup). `low`, `medium` and `high` pass for every vendor and model, as
//!    before. Any other value that is not a plain token (letters, digits, `.`, `_` or `-`; at
//!    most 64 characters) is refused with the text from before.
//! 2. After the session lookup gives the vendor ([`check_live_effort`]), a different plain token
//!    passes only when both:
//!    * the vendor's catalog lists the model with that effort, and
//!    * the vendor's CLI adapter accepts the effort for the model (`check_thinking_level`), so
//!      the catalog cannot admit an effort that a launch drops or refuses.
//! 3. A route with no CLI adapter (a webhook, for example) gets the rule from before: only
//!    `low`, `medium` and `high`.
//!
//! The catalog is the vendor's last good answer in [`CatalogCache`] ([`CatalogCache::peek`])
//! when the cache holds one. Otherwise it is the built-in catalog of the vendor's registered
//! catalog adapter ([`crate::vendors_api::built_in_catalog`]: pure, no I/O; a panic means no
//! catalog). The check never calls a catalog adapter's `catalog()`, never starts a refresh and
//! never waits for one. The model matches the catalog id without a trailing context-window tag
//! (`[1m]`), exactly first and then ASCII case-insensitively.
//!
//! The refusal text is the text from before, unless the catalog lists the model: then it names
//! the efforts the switch accepts for that model (the catalog's efforts that the CLI adapter
//! accepts, then `low`, `medium`, `high`).

use fl_core::vendor_adapter::VendorCatalog;

use crate::session_actions::validate_thinking_level;
use crate::vendors_api::CatalogCache;

/// The efforts the live switch accepts for every vendor and model (the rule before the catalog).
pub(crate) const LIVE_SWITCH_EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// `raw` trimmed and ASCII lowercase, as the live switch normalised it before. `Err` is the
/// refusal from before, for a value that is not `low`, `medium` or `high` and not a plain token
/// either. A plain token other than those three is `Ok` here; [`check_live_effort`] decides it
/// once the vendor is known.
pub(crate) fn normalize_live_effort(raw: &str) -> Result<String, String> {
    match validate_thinking_level(raw) {
        Ok(level) => Ok(level),
        Err(refused) => {
            let effort = raw.trim().to_ascii_lowercase();
            if fl_wire::vendor_adapter::is_plain_model_id(&effort) {
                Ok(effort)
            } else {
                Err(refused)
            }
        }
    }
}

/// Whether `effort` (from [`normalize_live_effort`]) passes for every vendor and model.
pub(crate) fn is_fixed_effort(effort: &str) -> bool {
    LIVE_SWITCH_EFFORTS.contains(&effort)
}

/// The refusal from before for an effort outside [`LIVE_SWITCH_EFFORTS`], with the field name.
pub(crate) fn fixed_refusal() -> String {
    validate_thinking_level("").unwrap_err()
}

/// Check `effort` (from [`normalize_live_effort`]) as the effort of `model` on `vendor` (see the
/// module documentation). `Err` is the whole message for the operator, with the field name.
pub(crate) fn check_live_effort(
    catalogs: &CatalogCache,
    vendor: &str,
    model: &str,
    effort: &str,
) -> Result<(), String> {
    if is_fixed_effort(effort) {
        return Ok(());
    }
    let Some(adapter) = fl_wire::vendor_adapter::lookup_vendor_cli_adapter(vendor) else {
        return Err(fixed_refusal());
    };
    let Some((model_id, listed)) = listed_efforts(catalogs, vendor, model) else {
        return Err(fixed_refusal());
    };
    let applies = |id: &str| adapter.check_thinking_level(Some(model), id).is_ok();
    if listed.iter().any(|id| id == effort) && applies(effort) {
        return Ok(());
    }
    let mut allowed: Vec<String> = Vec::new();
    let candidates = listed
        .into_iter()
        .filter(|id| applies(id))
        .chain(LIVE_SWITCH_EFFORTS.map(String::from));
    for id in candidates {
        if !allowed.contains(&id) {
            allowed.push(id);
        }
    }
    Err(format!(
        "thinking_level `{effort}` is not an effort of model `{model_id}`; allowed: {}",
        allowed.join(", ")
    ))
}

/// The catalog id of `model` and its effort ids (ASCII lowercase), when `vendor`'s catalog lists
/// the model: the cached answer when there is one, else the adapter's built-in catalog.
fn listed_efforts(
    catalogs: &CatalogCache,
    vendor: &str,
    model: &str,
) -> Option<(String, Vec<String>)> {
    match catalogs.peek(vendor, |catalog| model_efforts(catalog, model)) {
        Some(found) => found,
        None => crate::vendors_api::built_in_catalog(vendor)
            .and_then(|catalog| model_efforts(&catalog, model)),
    }
}

/// The catalog's id and effort ids (ASCII lowercase) for `model`, when the catalog lists it. A
/// trailing context-window tag (`[1m]`) is not part of the catalog id. An exact id match comes
/// first, then an ASCII case-insensitive one.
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
        found
            .efforts
            .iter()
            .map(|e| e.id.to_ascii_lowercase())
            .collect(),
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
        permission_presets: Vec::new(),
        permission_source: Provenance::built_in(),
    };
    catalog.validate().expect("a valid test catalog");
    catalog
}

#[cfg(test)]
#[path = "effort_check_tests.rs"]
mod tests;
