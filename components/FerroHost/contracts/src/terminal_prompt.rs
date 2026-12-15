use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Adapter, RouteEnvelope};

/// Raw hints for a terminal prompt. The adapter chooses their meaning and order.
/// This projection is in-memory only. Wire retains the admitted working directory.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalPromptBindings<'a> {
    pub tmux_target: Option<&'a str>,
    pub tmux_pane: Option<&'a str>,
    /// A legacy HostCli session may itself name a live terminal. Native session IDs
    /// on typed routes do not grant this hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_session: Option<&'a str>,
}

impl TerminalPromptBindings<'_> {
    pub fn envelope(self, vendor: &str, session_id: &str) -> RouteEnvelope<Value> {
        RouteEnvelope {
            vendor: vendor.trim().to_ascii_lowercase(),
            native_id: (!session_id.trim().is_empty()).then(|| session_id.to_owned()),
            payload: serde_json::to_value(self).expect("terminal bindings are strings"),
        }
    }
}

/// Whether the caller allows a prompt to run outside the existing terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalPromptMode {
    Prompt,
    LiveOnly,
}

/// The adapter's choice when none of its terminal targets is reachable.
pub enum TerminalPromptFallback {
    Refuse(&'static str),
    Headless {
        executable: PathBuf,
        output: TerminalPromptHeadlessOutput,
    },
}

/// How Wire observes the result of a headless turn.
pub enum TerminalPromptHeadlessOutput {
    /// Discard native output and use only the process exit status.
    StatusOnly { diagnostic_label: &'static str },
    /// Capture output for diagnostics and let the dialect classify stderr for one retry.
    CaptureForRetry,
}

/// Composer verification for a prompt sent to a live terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalPromptSubmission {
    TargetDefault,
    RuledComposer,
}

/// Ordered terminal hints and fallback policy. Wire probes and authorizes delivery.
pub struct TerminalPromptPlan {
    pub targets: Vec<String>,
    pub submission: TerminalPromptSubmission,
    pub fallback: TerminalPromptFallback,
}

/// Project an adapter-owned payload into a plan for a prompt to an admitted session.
pub trait TerminalPromptRoute: Adapter {
    /// A process-level override, independent of the admitted route data.
    fn headless_override_variable(&self) -> Option<&'static str> {
        None
    }

    fn plan_prompt(
        &self,
        route: &RouteEnvelope<Value>,
        mode: TerminalPromptMode,
        terminal_override_set: bool,
        headless_override: Option<&OsStr>,
    ) -> Result<TerminalPromptPlan, String>;

    fn headless_dialect(&self) -> Option<&dyn HeadlessWireDialect> {
        None
    }
}

/// Native CLI syntax used once Wire authorizes a headless fallback.
pub trait HeadlessWireDialect: Adapter {
    fn resume_argv(&self, native_id: &str, text: &str) -> Vec<String>;

    /// A single retry after a failed resume, using only the captured stderr as evidence.
    fn retry_argv(&self, _native_id: &str, _text: &str, _stderr: &str) -> Option<Vec<String>> {
        None
    }

    fn extra_environment(&self) -> Vec<(OsString, OsString)> {
        Vec::new()
    }
}
