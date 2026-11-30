//! `GET /api/v1/permissions/rule-sets`: the rule presets ([`Preset`], `RulePreset` in the
//! contracts) as FerroDeck shows and edits them (#667).
//!
//! The rule sets have one definition, [`PresetPolicy::policy`]. This endpoint derives its answer
//! from it, so FerroDeck keeps no copy of the matrices or of the canonical defaults.
//!
//! ```json
//! {"capabilities":[{"default":"ask","id":"fs_read_workspace"}, ...],
//!  "rule_sets":[{"effects":{"fs_read_external":"ask", ...},"id":"read-only",
//!                "pattern_rules":[]}, ...]}
//! ```
//!
//! * `capabilities`: every [`Capability`] in wire order, with its [`canonical_default`].
//! * `rule_sets`: every preset in display order ([`Preset::ALL`]). `id` is the preset's wire
//!   spelling. `effects` holds, for every capability, the effect of the preset's whole-capability
//!   rule, or the canonical default when the preset has none. `pattern_rules` holds the preset's
//!   rules that have a pattern, as [`Rule`] serializes them (none today).
//!
//! A preset's policy is that capability-effect matrix plus its pattern rules: the rules are the
//! `effects` that differ from the default, then `pattern_rules`. The preset's posture and
//! sandbox are not served: a launch takes them from the catalog preset or the request.
//!
//! Any authenticated caller may read, as for `GET /api/v1/vendors`.

use fl_core::permissions::{
    Capability, Effect, PermissionPolicy, PolicyError, Preset, PresetPolicy, canonical_default,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, HttpResponse};

const ROUTE: &str = "/api/v1/permissions/rule-sets";

pub(crate) fn route(req: &HttpRequest) -> Option<HttpResponse> {
    if req.path != ROUTE {
        return None;
    }
    if req.method != "GET" {
        return Some(
            HttpResponse::json(405, json!({"error": "rule-sets takes only GET"}))
                .with_header("Allow", "GET"),
        );
    }
    Some(match rule_sets_body() {
        Ok(body) => HttpResponse::json(200, body),
        // A preset that does not normalise is a programming error; the tests pin all four.
        Err(err) => HttpResponse::json(500, json!({"error": format!("rule preset: {err}")})),
    })
}

/// The body of `GET /api/v1/permissions/rule-sets`.
pub(crate) fn rule_sets_body() -> Result<Value, PolicyError> {
    let capabilities: Vec<Value> = Capability::ALL
        .iter()
        .map(|&capability| json!({"id": capability, "default": canonical_default(capability)}))
        .collect();
    let rule_sets = Preset::ALL
        .iter()
        .map(|&preset| rule_set(preset))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"capabilities": capabilities, "rule_sets": rule_sets}))
}

fn rule_set(preset: Preset) -> Result<Value, PolicyError> {
    let policy = preset.policy().normalized()?;
    let effects: Map<String, Value> = Capability::ALL
        .iter()
        .map(|&capability| {
            let effect = whole_capability_effect(&policy, capability);
            (capability.as_str().to_owned(), json!(effect))
        })
        .collect();
    let pattern_rules: Vec<_> = policy
        .rules
        .iter()
        .filter(|rule| rule.pattern.is_some())
        .collect();
    Ok(json!({
        "id": preset,
        "effects": effects,
        "pattern_rules": pattern_rules,
    }))
}

/// The effect of the whole-capability rule of `capability` (deny first, should a policy hold
/// more than one), or its canonical default.
fn whole_capability_effect(policy: &PermissionPolicy, capability: Capability) -> Effect {
    policy
        .rules_for(capability)
        .filter(|rule| rule.pattern.is_none())
        .map(|rule| rule.effect)
        .min_by_key(|effect| effect.rank())
        .unwrap_or_else(|| canonical_default(capability))
}

#[cfg(test)]
#[path = "permissions_api_tests.rs"]
mod tests;
