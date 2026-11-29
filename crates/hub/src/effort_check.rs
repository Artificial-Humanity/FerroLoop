//! How the Hub checks a thinking level (effort) for a vendor and model (#635, FerroHost phase 2).
//!
//! One rule, [`check_effort_for`], for the live model switch (`POST /api/v1/sessions/:id/model`),
//! spin-up and remodel:
//!
//! 1. The Hub trims the effort and makes it ASCII lowercase. The result must be a plain token
//!    (letters, digits, `.`, `_` or `-`; at most 64 characters).
//! 2. When the Hub has a cached catalog for the vendor and that catalog lists the model, the
//!    catalog decides: the effort must be one of the model's efforts. A model with no efforts
//!    takes no effort. The adapter catalog wins (owner decision D-a).
//! 3. Otherwise (no cached catalog, or a model the catalog does not list, for example a custom
//!    model id), the vendor's CLI adapter decides with its `check_thinking_level`, as spin-up did
//!    before. With no CLI adapter, the caller decides ([`WithoutCliAdapter`]): spin-up and
//!    remodel refuse the effort, as before (nothing applies it at launch). The live switch keeps
//!    it: such a route (a webhook, for example) is not a vendor id, and the switch only records
//!    the effort as an override there.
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
//! * Live switch: the fixed list `low`, `medium`, `high` is gone. An effort that the catalog or
//!   the vendor's CLI adapter accepts now passes, for example `xhigh` or `max` on a model whose
//!   catalog lists them, or on a vendor whose CLI adapter accepts any token. Before, these
//!   returned 400.
//! * Live switch: an effort that the catalog or the CLI adapter refuses is now a 400. Before, the
//!   switch accepted `low`, `medium` and `high` for every vendor and model, also a vendor with no
//!   efforts and a model that runs at one level only.
//! * Live switch on a route with no CLI adapter: any plain token now passes. Before, only
//!   `low`, `medium` and `high`.
//! * Spin-up and remodel: for a model that a cached catalog lists, an effort that is not in the
//!   model's list is now refused, also when the CLI adapter accepts it (for example a model whose
//!   catalog lists `low` to `high` and an adapter that accepts any token). For a pair the catalog
//!   does not know, nothing changes.
//! * Spin-up and remodel now keep the effort in lowercase (or as the catalog spells it).
//!
//! The restore of a failed remodel does not use the catalog: it starts the old session again
//! with the adapter check, so a tighter catalog cannot keep a persona down.

use fl_core::vendor_adapter::VendorCatalog;

use crate::vendors_api::CatalogCache;

/// What [`check_effort_for`] does when the catalog does not decide and the vendor has no CLI
/// adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WithoutCliAdapter {
    /// Refuse the effort: nothing applies it (spin-up and remodel).
    Refuse,
    /// Keep the normalized effort (the live switch, which only records it).
    Keep,
}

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

/// Check `raw` as the effort of `model` on `vendor` (see the module documentation). `catalogs`
/// is `None` where the Hub has no catalog cache (a direct CLI operation, a remodel's restore);
/// then the CLI adapter decides. `Ok` is the effort to store and pass to the vendor: the
/// catalog's id when the catalog decided, else the normalized effort. `Err` is a message for
/// the operator, without a field name.
pub(crate) fn check_effort_for(
    catalogs: Option<&CatalogCache>,
    vendor: &str,
    model: Option<&str>,
    raw: &str,
    without_adapter: WithoutCliAdapter,
) -> Result<String, String> {
    let effort = normalize_effort(raw)?;
    let listed =
        model.and_then(|model| catalogs?.peek(vendor, |catalog| model_efforts(catalog, model))?);
    if let Some((model_id, allowed)) = listed {
        return match allowed.iter().find(|id| id.eq_ignore_ascii_case(&effort)) {
            Some(id) => Ok(id.clone()),
            None => Err(not_offered(&effort, &model_id, &allowed)),
        };
    }
    match fl_wire::vendor_adapter::lookup_vendor_cli_adapter(vendor) {
        Some(adapter) => adapter
            .check_thinking_level(model, &effort)
            .map(|()| effort),
        None => match without_adapter {
            WithoutCliAdapter::Keep => Ok(effort),
            WithoutCliAdapter::Refuse => Err(format!(
                "vendor `{vendor}` does not support thinking_level; omit it"
            )),
        },
    }
}

/// The refusal when the catalog lists `model_id` but not `effort`: the model's effort ids in
/// catalog order, or `none`.
pub(crate) fn not_offered(effort: &str, model_id: &str, allowed: &[String]) -> String {
    let allowed = if allowed.is_empty() {
        "none".to_string()
    } else {
        allowed.join(", ")
    };
    format!("`{effort}` is not an effort of model `{model_id}`; allowed: {allowed}")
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
