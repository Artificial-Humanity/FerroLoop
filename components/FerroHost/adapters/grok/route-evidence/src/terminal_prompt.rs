use std::ffi::OsStr;
use std::path::PathBuf;

use ferrohost_contracts::{
    Adapter, HeadlessWireDialect, RouteEnvelope, TerminalPromptFallback,
    TerminalPromptHeadlessOutput, TerminalPromptMode, TerminalPromptPlan, TerminalPromptRoute,
    TerminalPromptSubmission,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::VENDOR_ID;
use crate::headless_wire::GrokHeadlessWireDialect;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalBindings<'a> {
    tmux_target: Option<&'a str>,
    tmux_pane: Option<&'a str>,
}

/// Grok prefers the pane ID over the named terminal target. Callers filter the raw hints.
pub fn ordered_terminal_targets<'a>(
    tmux_target: Option<&'a str>,
    tmux_pane: Option<&'a str>,
) -> [Option<&'a str>; 2] {
    [tmux_pane, tmux_target]
}

/// Project a legacy binding into the adapter's opaque prompt data. The caller retains the
/// independently admitted working directory, including platform-native paths.
pub fn terminal_prompt_envelope(
    session_id: &str,
    tmux_target: Option<&str>,
    tmux_pane: Option<&str>,
) -> RouteEnvelope<Value> {
    let bindings = TerminalBindings {
        tmux_target,
        tmux_pane,
    };
    RouteEnvelope {
        vendor: VENDOR_ID.to_owned(),
        native_id: (!session_id.trim().is_empty()).then(|| session_id.to_owned()),
        payload: serde_json::to_value(bindings).expect("terminal bindings are strings"),
    }
}

#[derive(Debug)]
pub struct GrokTerminalPromptRoute;

impl Adapter for GrokTerminalPromptRoute {
    fn vendor_id(&self) -> &'static str {
        VENDOR_ID
    }
}

impl TerminalPromptRoute for GrokTerminalPromptRoute {
    fn headless_dialect(&self) -> Option<&dyn HeadlessWireDialect> {
        Some(&GrokHeadlessWireDialect)
    }

    fn headless_override_variable(&self) -> Option<&'static str> {
        Some("FL_WIRE_GROK_BIN")
    }

    fn plan_prompt(
        &self,
        route: &RouteEnvelope<Value>,
        mode: TerminalPromptMode,
        terminal_override_set: bool,
        headless_override: Option<&OsStr>,
    ) -> Result<TerminalPromptPlan, String> {
        if route.vendor != self.vendor_id() || !route.payload.is_object() {
            return Err("invalid grok terminal route".into());
        }
        let bindings = TerminalBindings::deserialize(&route.payload)
            .map_err(|_| "invalid grok terminal route".to_owned())?;
        let live_only = mode == TerminalPromptMode::LiveOnly;
        let mut targets = Vec::new();
        if live_only || terminal_override_set || headless_override.is_none() {
            for target in ordered_terminal_targets(bindings.tmux_target, bindings.tmux_pane)
                .into_iter()
                .flatten()
                .map(str::trim)
                .filter(|target| !target.is_empty())
            {
                if !targets.iter().any(|known| known == target) {
                    targets.push(target.to_owned());
                }
            }
        }
        let fallback = if live_only {
            TerminalPromptFallback::Refuse("the grok route's tmux pane is not live")
        } else if route
            .native_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            // A provisional terminal has no session file. Starting a headless turn could
            // pick a different native session.
            TerminalPromptFallback::Refuse(
                "grok route has no session id and tmux delivery did not run",
            )
        } else {
            TerminalPromptFallback::Headless {
                executable: PathBuf::from(
                    headless_override.unwrap_or_else(|| OsStr::new(VENDOR_ID)),
                ),
                output: TerminalPromptHeadlessOutput::CaptureForRetry,
            }
        };
        Ok(TerminalPromptPlan {
            targets,
            submission: TerminalPromptSubmission::TargetDefault,
            fallback,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_targets_follow_mode_and_overrides() {
        let route = terminal_prompt_envelope("session", Some(" named:window "), Some(" %8 "));
        let bin = OsStr::new("/fixture/grok");
        for (mode, tmux, grok, expected) in [
            (
                TerminalPromptMode::Prompt,
                false,
                None,
                vec!["%8", "named:window"],
            ),
            (TerminalPromptMode::Prompt, false, Some(bin), vec![]),
            (
                TerminalPromptMode::Prompt,
                true,
                Some(bin),
                vec!["%8", "named:window"],
            ),
            (
                TerminalPromptMode::LiveOnly,
                false,
                Some(bin),
                vec!["%8", "named:window"],
            ),
        ] {
            let plan = GrokTerminalPromptRoute
                .plan_prompt(&route, mode, tmux, grok)
                .unwrap();
            assert_eq!(plan.targets, expected);
            assert_eq!(plan.submission, TerminalPromptSubmission::TargetDefault);
            match (mode, plan.fallback) {
                (TerminalPromptMode::LiveOnly, TerminalPromptFallback::Refuse(_)) => (),
                (
                    TerminalPromptMode::Prompt,
                    TerminalPromptFallback::Headless {
                        executable,
                        output: TerminalPromptHeadlessOutput::CaptureForRetry,
                    },
                ) => {
                    assert_eq!(
                        executable,
                        PathBuf::from(grok.unwrap_or_else(|| OsStr::new("grok")))
                    );
                }
                _ => panic!("unexpected prompt fallback"),
            }
        }
    }

    #[test]
    fn provisional_routes_can_paste_but_cannot_start_a_native_turn() {
        let route = terminal_prompt_envelope("   ", Some("%8"), Some(" %8 "));
        let plan = GrokTerminalPromptRoute
            .plan_prompt(&route, TerminalPromptMode::Prompt, false, None)
            .unwrap();
        assert_eq!(route.native_id, None);
        assert_eq!(plan.targets, ["%8"]);
        assert!(matches!(
            plan.fallback,
            TerminalPromptFallback::Refuse(
                "grok route has no session id and tmux delivery did not run"
            )
        ));
    }

    #[test]
    fn prompt_payload_shape_is_strict_and_route_errors_redact_it() {
        let mut route = terminal_prompt_envelope("session", None, Some("%8"));
        for payload in [
            serde_json::json!({ "tmux_pane": "%8", "executable": "fixture-secret" }),
            serde_json::json!([null, "%8"]),
        ] {
            route.payload = payload;
            assert!(matches!(
                GrokTerminalPromptRoute.plan_prompt(&route, TerminalPromptMode::Prompt, false, None),
                Err(err) if err == "invalid grok terminal route"
            ));
        }
    }
}
