use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use ferrohost_contracts::{
    Adapter, HeadlessWireDialect, RouteEnvelope, TerminalPromptFallback,
    TerminalPromptHeadlessOutput, TerminalPromptMode, TerminalPromptPlan, TerminalPromptRoute,
    TerminalPromptSubmission,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::VENDOR_ID;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalBindings<'a> {
    tmux_target: Option<&'a str>,
    tmux_pane: Option<&'a str>,
}

/// Muse prefers the named terminal target over the pane ID. Callers filter the raw hints.
pub fn ordered_terminal_targets<'a>(
    tmux_target: Option<&'a str>,
    tmux_pane: Option<&'a str>,
) -> [Option<&'a str>; 2] {
    [tmux_target, tmux_pane]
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
pub struct MuseTerminalPromptRoute;

impl Adapter for MuseTerminalPromptRoute {
    fn vendor_id(&self) -> &'static str {
        VENDOR_ID
    }
}

impl TerminalPromptRoute for MuseTerminalPromptRoute {
    fn headless_dialect(&self) -> Option<&dyn HeadlessWireDialect> {
        Some(self)
    }

    fn headless_override_variable(&self) -> Option<&'static str> {
        Some("FL_WIRE_MUSE_BIN")
    }

    fn plan_prompt(
        &self,
        route: &RouteEnvelope<Value>,
        mode: TerminalPromptMode,
        terminal_override_set: bool,
        headless_override: Option<&OsStr>,
    ) -> Result<TerminalPromptPlan, String> {
        if route.vendor != self.vendor_id() || !route.payload.is_object() {
            return Err("invalid muse terminal route".into());
        }
        let bindings = TerminalBindings::deserialize(&route.payload)
            .map_err(|_| "invalid muse terminal route".to_owned())?;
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
            TerminalPromptFallback::Refuse("the muse route's tmux window and pane are not live")
        } else if route
            .native_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            // An unbound terminal can accept input. A headless turn would start another session.
            TerminalPromptFallback::Refuse(
                "muse route has no session id yet and its tmux window is not live, so the prompt \
                 cannot be delivered",
            )
        } else {
            TerminalPromptFallback::Headless {
                executable: PathBuf::from(
                    headless_override.unwrap_or_else(|| OsStr::new(VENDOR_ID)),
                ),
                output: TerminalPromptHeadlessOutput::StatusOnly {
                    diagnostic_label: "muse exec",
                },
            }
        };
        Ok(TerminalPromptPlan {
            targets,
            submission: TerminalPromptSubmission::RuledComposer,
            fallback,
        })
    }
}

impl HeadlessWireDialect for MuseTerminalPromptRoute {
    fn resume_argv(&self, native_id: &str, text: &str) -> Vec<String> {
        ["exec", "--session-id", native_id, "--json", text]
            .map(str::to_owned)
            .into()
    }

    fn extra_environment(&self) -> Vec<(OsString, OsString)> {
        vec![("MUSE_NO_AUTO_UPDATE".into(), "1".into())]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_targets_follow_mode_and_overrides() {
        let route = terminal_prompt_envelope(" session ", Some(" named:window "), Some(" %8 "));
        assert_eq!(route.native_id.as_deref(), Some(" session "));
        let bin = OsStr::new("/fixture/muse");
        for (mode, tmux, muse, expected) in [
            (
                TerminalPromptMode::Prompt,
                false,
                None,
                vec!["named:window", "%8"],
            ),
            (TerminalPromptMode::Prompt, false, Some(bin), vec![]),
            (
                TerminalPromptMode::Prompt,
                true,
                Some(bin),
                vec!["named:window", "%8"],
            ),
            (
                TerminalPromptMode::LiveOnly,
                false,
                Some(bin),
                vec!["named:window", "%8"],
            ),
        ] {
            let plan = MuseTerminalPromptRoute
                .plan_prompt(&route, mode, tmux, muse)
                .unwrap();
            assert_eq!(plan.targets, expected);
            assert_eq!(plan.submission, TerminalPromptSubmission::RuledComposer);
            match (mode, plan.fallback) {
                (TerminalPromptMode::LiveOnly, TerminalPromptFallback::Refuse(_)) => (),
                (
                    TerminalPromptMode::Prompt,
                    TerminalPromptFallback::Headless {
                        executable,
                        output:
                            TerminalPromptHeadlessOutput::StatusOnly {
                                diagnostic_label: "muse exec",
                            },
                    },
                ) => {
                    assert_eq!(
                        executable,
                        PathBuf::from(muse.unwrap_or_else(|| OsStr::new("muse")))
                    );
                }
                _ => panic!("unexpected prompt fallback"),
            }
        }
    }

    #[test]
    fn provisional_routes_can_paste_but_cannot_start_a_native_turn() {
        let route = terminal_prompt_envelope("   ", Some("%8"), Some(" %8 "));
        let plan = MuseTerminalPromptRoute
            .plan_prompt(&route, TerminalPromptMode::Prompt, false, None)
            .unwrap();
        assert_eq!(route.native_id, None);
        assert_eq!(plan.targets, ["%8"]);
        assert!(matches!(
            plan.fallback,
            TerminalPromptFallback::Refuse(
                "muse route has no session id yet and its tmux window is not live, so the prompt \
                 cannot be delivered"
            )
        ));
    }

    #[test]
    fn headless_dialect_keeps_native_argv_environment_and_one_attempt() {
        let adapter = MuseTerminalPromptRoute;
        assert_eq!(
            adapter.headless_override_variable(),
            Some("FL_WIRE_MUSE_BIN")
        );
        let dialect = adapter.headless_dialect().unwrap();
        let prompt = "--flag-shaped text\nand a second line";
        assert_eq!(
            dialect.resume_argv(" session ", prompt),
            ["exec", "--session-id", " session ", "--json", prompt],
        );
        assert_eq!(
            dialect.extra_environment(),
            [("MUSE_NO_AUTO_UPDATE".into(), "1".into())],
        );
        assert!(
            dialect
                .retry_argv("session", prompt, "session not found")
                .is_none()
        );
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
                MuseTerminalPromptRoute.plan_prompt(&route, TerminalPromptMode::Prompt, false, None),
                Err(err) if err == "invalid muse terminal route"
            ));
        }
    }
}
