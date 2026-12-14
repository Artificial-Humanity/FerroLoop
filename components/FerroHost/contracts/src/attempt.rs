//! Formats one standalone CLI invocation and interprets the output it returns.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use crate::Adapter;

/// The inputs a native dialect can use when building arguments.
pub struct AttemptInvocation<'a> {
    pub project_root: &'a Path,
    pub instruction: &'a str,
    pub budget_usd_micros: u64,
}

/// Text and accounting returned by a native CLI, before application policy is applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptOutput {
    pub excerpt_text: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub vendor_cost_usd_micros: Option<u64>,
}

/// Vendor-specific formatting for a single CLI process. The caller supervises the
/// process, bounds output reads, and enforces cost and time limits.
pub trait AttemptDialect: Adapter {
    fn default_binary(&self) -> &'static str;
    fn argv(&self, input: AttemptInvocation<'_>) -> Vec<String>;
    fn parse_output(&self, stdout: &[u8], stderr: &[u8]) -> AttemptOutput;
}

/// The explicitly assembled CLI dialects for an application.
#[derive(Debug, Default)]
pub struct AttemptDialectRegistry {
    adapters: BTreeMap<&'static str, Arc<dyn AttemptDialect>>,
}

impl AttemptDialectRegistry {
    /// Install a dialect for its canonical, lowercase vendor ID.
    pub fn register(&mut self, adapter: Arc<dyn AttemptDialect>) {
        self.adapters.insert(adapter.vendor_id(), adapter);
    }

    /// Find the dialect for a canonical vendor ID.
    pub fn lookup(&self, vendor_id: &str) -> Option<Arc<dyn AttemptDialect>> {
        self.adapters.get(vendor_id).cloned()
    }
}
