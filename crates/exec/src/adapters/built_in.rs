//! Bind native argument and output dialects to the generic process harness.

use super::{CliDialect, LivenessSink, ParsedOutput, ProcessHarness};
use crate::runner::{AttemptError, AttemptOutcome, AttemptSpec};
use ferrohost_contracts::{AttemptDialect, AttemptDialectRegistry, AttemptInvocation};
use fl_core::ids::ProjectId;
use fl_core::iri::Iri;
use fl_core::telemetry::{AdapterKind, RateCard};
use std::sync::{Arc, OnceLock};
use tokio::time::Duration;

static DIALECTS: OnceLock<AttemptDialectRegistry> = OnceLock::new();

/// Install the native built-in CLI dialects before constructing runners.
/// The five bundled dialects remain available to embedders and fill any missing entries.
/// Third-party runner registration is independent of this assembly.
pub fn install_attempt_dialects(
    registry: AttemptDialectRegistry,
) -> Result<(), AttemptDialectRegistry> {
    DIALECTS.set(registry)
}

pub(super) struct BoundDialect {
    kind: AdapterKind,
    native: Arc<dyn AttemptDialect>,
}

pub(super) fn invocation(spec: &AttemptSpec) -> AttemptInvocation<'_> {
    AttemptInvocation {
        project_root: &spec.project_root,
        instruction: &spec.instruction,
        budget_usd_micros: spec.budget_usd_micros,
    }
}

impl CliDialect for BoundDialect {
    fn kind(&self) -> AdapterKind {
        self.kind
    }

    fn default_binary(&self) -> &'static str {
        self.native.default_binary()
    }

    fn argv(&self, spec: &AttemptSpec) -> Vec<String> {
        self.native.argv(invocation(spec))
    }

    fn parse_output(&self, stdout: &[u8], stderr: &[u8]) -> ParsedOutput {
        self.native.parse_output(stdout, stderr).into()
    }
}

fn native_default(kind: AdapterKind) -> Arc<dyn AttemptDialect> {
    match kind {
        AdapterKind::Antigravity => {
            Arc::new(ferrohost_antigravity_attempt::AntigravityAttemptDialect)
        }
        AdapterKind::Claude => Arc::new(ferrohost_claude_attempt::ClaudeAttemptDialect),
        AdapterKind::Codex => Arc::new(ferrohost_codex_attempt::CodexAttemptDialect),
        AdapterKind::Grok => Arc::new(ferrohost_grok_attempt::GrokAttemptDialect),
        AdapterKind::Muse => Arc::new(ferrohost_muse_attempt::MuseAttemptDialect),
    }
}

pub(super) struct BuiltinRunner(ProcessHarness<BoundDialect>);

impl BuiltinRunner {
    pub(super) fn new(kind: AdapterKind, binary_override: Option<String>) -> Self {
        let native = DIALECTS
            .get()
            .and_then(|registry| registry.lookup(kind.as_wire()))
            .unwrap_or_else(|| native_default(kind));
        let dialect = BoundDialect { kind, native };
        let binary = binary_override.unwrap_or_else(|| dialect.default_binary().to_owned());
        Self(ProcessHarness::new(binary, dialect))
    }

    pub(super) fn with_rate_card(self, rate_card: Option<RateCard>) -> Self {
        Self(self.0.with_rate_card(rate_card))
    }

    pub(super) fn with_env_pass(self, names: Vec<String>) -> Self {
        Self(self.0.with_env_pass(names))
    }

    pub(super) fn with_heartbeat_interval(self, interval: Duration) -> Self {
        Self(self.0.with_heartbeat_interval(interval))
    }

    pub(super) fn with_liveness(
        self,
        attempt_id: Iri,
        project: ProjectId,
        agent: Option<String>,
        sink: LivenessSink,
    ) -> Self {
        Self(self.0.with_liveness(attempt_id, project, agent, sink))
    }

    pub(super) async fn attempt(&self, spec: AttemptSpec) -> Result<AttemptOutcome, AttemptError> {
        Ok(self.0.run(spec).await)
    }
}

/// Keep the existing typed Runner APIs as facades for the composed dialects.
macro_rules! builtin_runner {
    ($name:ident, $dialect:ident, $kind:ident, $native:path) => {
        use super::LivenessSink;
        use super::built_in::{BuiltinRunner, invocation};
        use super::{CliDialect, ParsedOutput};
        use crate::runner::{AttemptError, AttemptOutcome, AttemptSpec, Runner};
        use ferrohost_contracts::AttemptDialect;
        use fl_core::ids::ProjectId;
        use fl_core::iri::Iri;
        use fl_core::telemetry::{AdapterKind, RateCard};
        use tokio::time::Duration;

        /// Native standalone CLI argument and output format for use with a custom harness.
        #[derive(Debug, Clone, Copy, Default)]
        pub struct $dialect;

        impl CliDialect for $dialect {
            fn kind(&self) -> AdapterKind {
                AdapterKind::$kind
            }

            fn default_binary(&self) -> &'static str {
                $native.default_binary()
            }

            fn argv(&self, spec: &AttemptSpec) -> Vec<String> {
                $native.argv(invocation(spec))
            }

            fn parse_output(&self, stdout: &[u8], stderr: &[u8]) -> ParsedOutput {
                $native.parse_output(stdout, stderr).into()
            }
        }

        /// Runs one standalone CLI attempt through the native dialect.
        pub struct $name(pub(super) BuiltinRunner);

        impl $name {
            /// Use an explicit binary.
            pub fn new(binary: String) -> Self {
                Self(BuiltinRunner::new(AdapterKind::$kind, Some(binary)))
            }

            pub fn with_rate_card(self, rate_card: Option<RateCard>) -> Self {
                Self(self.0.with_rate_card(rate_card))
            }

            /// Names parent variables to copy to the child (see [`crate::child_env`]).
            pub fn with_env_pass(self, names: Vec<String>) -> Self {
                Self(self.0.with_env_pass(names))
            }

            pub fn with_heartbeat_interval(self, interval: Duration) -> Self {
                Self(self.0.with_heartbeat_interval(interval))
            }

            pub fn with_liveness(
                self,
                attempt_id: Iri,
                project: ProjectId,
                agent: Option<String>,
                sink: LivenessSink,
            ) -> Self {
                Self(self.0.with_liveness(attempt_id, project, agent, sink))
            }
        }

        impl Runner for $name {
            fn id(&self) -> &str {
                AdapterKind::$kind.as_wire()
            }

            async fn attempt(&self, spec: AttemptSpec) -> Result<AttemptOutcome, AttemptError> {
                self.0.attempt(spec).await
            }
        }
    };
}

pub(super) use builtin_runner;
