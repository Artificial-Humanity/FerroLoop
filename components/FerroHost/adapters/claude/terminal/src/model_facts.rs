/// A stock Claude Code model and its catalog choices.
#[derive(Debug, Clone, Copy)]
pub struct ClaudeStockModel {
    pub id: &'static str,
    pub context_window: u64,
    pub efforts: &'static [&'static str],
}

const STANDARD_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const HAIKU_EFFORTS: &[&str] = &["low", "medium", "high"];

/// Claude Code's stock model choices in display order.
pub const CLAUDE_STOCK_MODELS: [ClaudeStockModel; 3] = [
    ClaudeStockModel {
        id: "claude-opus-5-5",
        context_window: 1_000_000,
        efforts: STANDARD_EFFORTS,
    },
    ClaudeStockModel {
        id: "claude-sonnet-5-5",
        context_window: 1_000_000,
        efforts: STANDARD_EFFORTS,
    },
    ClaudeStockModel {
        id: "claude-haiku-4-5",
        context_window: 200_000,
        efforts: HAIKU_EFFORTS,
    },
];
