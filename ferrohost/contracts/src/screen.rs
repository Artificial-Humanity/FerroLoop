//! The `Screen` contract and its data: the startup prompts the host answers right after a
//! vendor CLI starts.
//!
//! `StartupPromptRule` moved from `fl_wire::vendor_adapter` (#635), which re-exports it.

use crate::adapter::Adapter;

/// Interactive startup modal or trust prompt that the host supervisor dismisses or accepts on
/// first launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupPromptRule {
    pub match_text: &'static str,
    pub response_keys: &'static str,
    pub warn_on_miss: bool,
}

/// The `Screen` contract. Phase 1 (#635) holds only the startup prompts; screen profiles and
/// screen classification come later.
pub trait Screen: Adapter {
    /// Interactive startup prompts to poll and answer right after spawning.
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &[]
    }
}
