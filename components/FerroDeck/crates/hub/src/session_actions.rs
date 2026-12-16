//! Logic behind the session control endpoints (`interrupt`, `model`, `bulk-action`) that does
//! not need the HTTP layer: input validation, the in-memory model override, and the interrupt
//! dispatch. The handlers live in `api.rs`.

use std::collections::BTreeMap;

use fl_wire::dispatcher::{InterruptPlan, plan_interrupt, run_interrupt};
use fl_wire::identity::{RouteTable, VendorRoute};

use crate::PromptRoute;
use crate::discovery::DiscoveredSessionSummary;
use crate::lifecycle::{self, HostedSessionRecord, LifecycleEnv};

/// Longest model id the model endpoint accepts.
pub const MAX_MODEL_CHARS: usize = 128;
/// `method` reported when the interrupt was planned but real dispatch is switched off.
pub const METHOD_NOOP_TEST: &str = "noop-test";
/// `method` reported when the model was recorded and the vendor CLI was sent `/model <id>`.
pub const METHOD_OPERATOR_PROMPT: &str = "operator-prompt";
/// `method` reported when the model was recorded but nothing reached a CLI.
pub const METHOD_OVERRIDE_ONLY: &str = "override-only";

/// A model the operator chose for a session through `POST /api/v1/sessions/:id/model`.
/// It lives in memory (see `HubState::set_session_model_override`) and is lost on hub restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOverride {
    pub model: String,
    pub thinking_level: Option<String>,
}

impl ModelOverride {
    fn apply(&self, session: &mut DiscoveredSessionSummary) {
        session.model = Some(self.model.clone());
        if self.thinking_level.is_some() {
            session.thinking_level.clone_from(&self.thinking_level);
        }
    }
}

/// Keep the caller-visible lookup key separate from the identity that owns the choice.
/// In particular a mixed-case alias and the exact ID replace the same map entry.
#[derive(Debug)]
struct BoundModel {
    key: String,
    owner: Option<(String, String)>,
    registration: Option<PromptRoute>,
    choice: ModelOverride,
}

impl BoundModel {
    fn matches(&self, session: &DiscoveredSessionSummary, routes: &RouteTable) -> bool {
        let Some((vendor, name)) = &self.owner else {
            return true;
        };
        session.adapter == *vendor
            && session
                .persona
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(name))
            && self
                .registration
                .as_deref()
                .zip(routes.get(name))
                .is_some_and(|(expected, current)| {
                    lifecycle::same_registration(expected, &current.route)
                })
    }
}

#[derive(Debug, Default)]
pub(crate) struct ModelOverrides {
    native: BTreeMap<String, BoundModel>,
    // A hosted run can precede its first registration. Keep sibling vendors separate.
    pending: BTreeMap<(String, String), ModelOverride>,
}

impl ModelOverrides {
    pub(crate) fn set_native(
        &mut self,
        id: &str,
        key: &str,
        owner: Option<(&str, &str)>,
        route: Option<&VendorRoute>,
        choice: ModelOverride,
    ) {
        let owner =
            owner.map(|(vendor, persona)| (vendor.to_owned(), persona.to_ascii_lowercase()));
        if let Some(owner) = &owner {
            self.pending.remove(owner);
            // A rotated ID takes over its persona's alias. A namesake's exact ID
            // can have the same spelling but belongs to a different persona.
            if key == owner.1 {
                self.native.retain(|_, entry| {
                    entry.key != key || entry.owner.as_ref().is_none_or(|(_, name)| name != key)
                });
            }
        }
        self.native.insert(
            id.to_owned(),
            BoundModel {
                key: key.to_owned(),
                owner,
                registration: route.map(|r| PromptRoute {
                    route: std::sync::Arc::new(r.clone()),
                    pane: None,
                }),
                choice,
            },
        );
    }

    pub(crate) fn set_pending(&mut self, vendor: &str, persona: &str, choice: ModelOverride) {
        let owner = (vendor.to_owned(), persona.to_ascii_lowercase());
        self.native
            .retain(|_, entry| entry.owner.as_ref() != Some(&owner));
        self.pending.insert(owner, choice);
    }

    fn unique_pending(&self, persona: &str) -> Option<(&str, &ModelOverride)> {
        let mut matches = self.pending.iter().filter(|((_, name), _)| name == persona);
        let ((vendor, _), choice) = matches.next()?;
        matches.next().is_none().then_some((vendor, choice))
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn webhook_choice(
        &self,
        persona: &str,
        hosted: &[HostedSessionRecord],
    ) -> Option<(&str, &ModelOverride)> {
        let (vendor, choice) = self.unique_pending(persona)?;
        // A sibling vendor can be live without having a pending choice of its own.
        let mut owners = hosted.iter().filter(|record| {
            lifecycle::is_live_hosted(record) && record.persona.eq_ignore_ascii_case(persona)
        });
        (owners.next()?.vendor == vendor && owners.next().is_none()).then_some((vendor, choice))
    }

    pub(crate) fn retire_pending(&mut self, vendor: String, persona: &str) {
        self.pending.remove(&(vendor, persona.to_ascii_lowercase()));
    }

    pub(crate) fn get(&self, key: &str) -> Option<&ModelOverride> {
        self.native
            .get(key)
            .filter(|entry| entry.key == key)
            .or_else(|| self.native.values().find(|entry| entry.key == key))
            .map(|entry| &entry.choice)
            .or_else(|| self.unique_pending(key).map(|(_, choice)| choice))
    }

    pub(crate) fn clear(&mut self, key: &str) {
        self.native
            .retain(|id, entry| id != key && entry.key != key);
        self.pending
            .retain(|(_, name), _| !name.eq_ignore_ascii_case(key));
    }

    pub(crate) fn apply(
        &self,
        sessions: &mut [DiscoveredSessionSummary],
        routes: &RouteTable,
        hosted: &[HostedSessionRecord],
    ) {
        if self.native.is_empty() && self.pending.is_empty() {
            return;
        }
        for session in sessions {
            if let Some(entry) = self.native.get(&session.id)
                && entry.matches(session, routes)
            {
                entry.choice.apply(session);
            } else if let Some(name) = &session.persona {
                let persona = name.to_ascii_lowercase();
                let pending = if session.adapter == "webhook" {
                    self.webhook_choice(&persona, hosted)
                        .map(|(_, choice)| choice)
                } else {
                    self.pending.get(&(session.adapter.clone(), persona))
                };
                if let Some(choice) = pending {
                    choice.apply(session);
                }
            }
        }
    }
}

/// A model id the endpoint accepts: trimmed, non-empty, one line, at most
/// [`MAX_MODEL_CHARS`] characters and no control character, because it is later
/// pasted into a CLI as `/model <id>`.
pub fn validate_model(raw: &str) -> Result<String, String> {
    let model = raw.trim();
    if model.is_empty() {
        return Err("model must not be empty".to_string());
    }
    if model.chars().count() > MAX_MODEL_CHARS {
        return Err(format!(
            "model must be at most {MAX_MODEL_CHARS} characters"
        ));
    }
    if model.chars().any(char::is_control) {
        return Err("model must be a single line with no control characters".to_string());
    }
    Ok(model.to_string())
}

/// `low`, `medium` or `high` in any case, normalized to lowercase.
pub fn validate_thinking_level(raw: &str) -> Result<String, String> {
    let level = raw.trim().to_ascii_lowercase();
    match level.as_str() {
        "low" | "medium" | "high" => Ok(level),
        _ => Err("thinking_level must be one of low, medium, high".to_string()),
    }
}

/// Apply a caller-supplied, unqualified map to a single discovery snapshot. Hub state
/// uses `ModelOverrides` to retain ownership across snapshots.
pub fn apply_model_overrides(
    sessions: &mut [DiscoveredSessionSummary],
    overrides: &BTreeMap<String, ModelOverride>,
) {
    if overrides.is_empty() {
        return;
    }
    // A native ID can also be another session's persona. Its choice belongs only to the ID.
    let mut by_persona: BTreeMap<_, _> = overrides.iter().collect();
    for session in sessions.iter() {
        by_persona.remove(&session.id);
    }
    for session in sessions {
        let found = overrides.get(&session.id).or_else(|| {
            session
                .persona
                .as_deref()
                .and_then(|persona| by_persona.get(&persona.to_ascii_lowercase()).copied())
        });
        if let Some(over) = found {
            over.apply(session);
        }
    }
}

/// Vendor name of a route, as discovery names the adapter.
pub fn route_vendor(route: &VendorRoute) -> &'static str {
    match route {
        VendorRoute::Claude { .. } => "claude",
        VendorRoute::Agy { .. } => "antigravity",
        VendorRoute::Codex { .. } => "codex",
        VendorRoute::Muse { .. } => "muse",
        VendorRoute::Grok { .. } => "grok",
        VendorRoute::Webhook { .. } => "webhook",
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static LAST_INTERRUPT: std::cell::Cell<Option<VendorRoute>> = const { std::cell::Cell::new(None) };
}

/// Interrupt the turn running on `route` and return the `method` label.
///
/// The plan is built first, so a route that cannot be interrupted is an error in every mode.
/// When `env.spawn_runtime` is false (`cfg(test)` or `FL_TEST_SPINUP_NO_SPAWN=1`) nothing is
/// sent to tmux or a language server and the method is [`METHOD_NOOP_TEST`].
pub fn interrupt_route(
    env: &LifecycleEnv<'_>,
    route: &VendorRoute,
    tmux_fallback: Option<&str>,
) -> Result<&'static str, String> {
    #[cfg(test)]
    LAST_INTERRUPT.set(Some(route.clone()));
    let mut plan = plan_interrupt(route, tmux_fallback)?;
    // Wire can also try a reusable window. Stop needs the selected pane
    // even when the window is still live or the pane has disappeared.
    if let InterruptPlan::TmuxKey { targets, .. } = &mut plan {
        let pane = match route {
            VendorRoute::Muse {
                tmux_pane,
                tmux_target,
                ..
            }
            | VendorRoute::Grok {
                tmux_pane,
                tmux_target,
                ..
            } => tmux_pane.as_deref().or(tmux_target.as_deref()),
            _ => tmux_fallback,
        };
        let pane = pane
            .map(str::trim)
            .filter(|value| {
                value.strip_prefix('%').is_some_and(|id| {
                    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            .ok_or_else(|| "no registered tmux pane for the session".to_string())?;
        targets.retain(|target| target == pane);
    }
    if !env.spawn_runtime {
        return Ok(METHOD_NOOP_TEST);
    }
    run_interrupt(&plan)?;
    Ok(plan.method())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_validation_rejects_blank_long_multiline_and_control_input() {
        assert_eq!(validate_model("  gpt-6-sol ").unwrap(), "gpt-6-sol");
        for bad in ["", "   ", "a\nb", "a\rb", "a\tb", "a\u{7}b", "a\u{1b}[31m"] {
            assert!(validate_model(bad).is_err(), "{bad:?}");
        }
        assert!(validate_model(&"m".repeat(MAX_MODEL_CHARS)).is_ok());
        assert!(validate_model(&"m".repeat(MAX_MODEL_CHARS + 1)).is_err());
    }

    #[test]
    fn thinking_level_is_one_of_three_and_lowercased() {
        assert_eq!(validate_thinking_level(" HIGH ").unwrap(), "high");
        assert_eq!(validate_thinking_level("Low").unwrap(), "low");
        for bad in ["", "max", "extreme", "med", "high\n"] {
            // A trailing newline is trimmed, so only the first four are errors.
            let r = validate_thinking_level(bad);
            assert_eq!(r.is_err(), bad != "high\n", "{bad:?}");
        }
    }

    fn session(id: &str, persona: Option<&str>) -> DiscoveredSessionSummary {
        DiscoveredSessionSummary {
            id: id.to_string(),
            source: "route".to_string(),
            adapter: "claude".to_string(),
            persona: persona.map(str::to_string),
            status: "active".to_string(),
            updated_at: None,
            cwd: None,
            record_id: None,
            transcript_path: None,
            quota_usage: None,
            model: Some("discovered-model".to_string()),
            thinking_level: Some("low".to_string()),
            available_models: Vec::new(),
        }
    }

    fn over(model: &str, thinking: Option<&str>) -> ModelOverride {
        ModelOverride {
            model: model.to_string(),
            thinking_level: thinking.map(str::to_string),
        }
    }

    #[test]
    fn overrides_match_by_id_first_then_by_lowercased_persona() {
        let mut sessions = vec![
            session("claude:ada", Some("Ada")),
            session("codex:bob", Some("Bob")),
            session("grok:cy", None),
        ];
        let overrides = BTreeMap::from([
            ("claude:ada".to_string(), over("by-id", None)),
            // A persona key that also names session 1: the id key wins.
            ("ada".to_string(), over("by-persona-loses", Some("high"))),
            ("bob".to_string(), over("by-persona", Some("high"))),
        ]);
        apply_model_overrides(&mut sessions, &overrides);
        assert_eq!(sessions[0].model.as_deref(), Some("by-id"));
        // No thinking level in the override: the discovered one stays.
        assert_eq!(sessions[0].thinking_level.as_deref(), Some("low"));
        assert_eq!(sessions[1].model.as_deref(), Some("by-persona"));
        assert_eq!(sessions[1].thinking_level.as_deref(), Some("high"));
        // No id match and no persona: untouched.
        assert_eq!(sessions[2].model.as_deref(), Some("discovered-model"));
    }

    #[test]
    fn an_uppercase_override_key_is_never_matched_by_persona() {
        // `HubState::set_session_model_override` lowercases persona keys, so a key that still
        // has capitals can only match a session id exactly.
        let mut sessions = vec![session("x", Some("Ada"))];
        let overrides = BTreeMap::from([("Ada".to_string(), over("m", None))]);
        apply_model_overrides(&mut sessions, &overrides);
        assert_eq!(sessions[0].model.as_deref(), Some("discovered-model"));
    }

    #[test]
    fn model_validation_counts_characters_not_bytes_and_keeps_inner_spaces() {
        // 128 two-byte characters are within the cap; a model may hold spaces and unicode.
        assert!(validate_model(&"é".repeat(MAX_MODEL_CHARS)).is_ok());
        assert!(validate_model(&"é".repeat(MAX_MODEL_CHARS + 1)).is_err());
        assert_eq!(
            validate_model("gpt 5 (preview)").unwrap(),
            "gpt 5 (preview)"
        );
        // C1 controls (NEL and friends) are controls too.
        assert!(validate_model("a\u{85}b").is_err());
        assert!(validate_model("a\u{9b}31m").is_err());
    }
}
