//! Screen data: the startup prompts the host answers right after a vendor CLI starts.
//!
//! Moved from `fl_wire::vendor_adapter` (#635), which re-exports it.

/// Interactive startup modal or trust prompt that the host supervisor dismisses or accepts on
/// first launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupPromptRule {
    pub match_text: &'static str,
    pub response_keys: &'static str,
    pub warn_on_miss: bool,
}
