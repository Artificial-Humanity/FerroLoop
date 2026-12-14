//! Grok's implementation of FerroHost adapter contracts.

mod catalog;
mod doctor;
mod mcp;

pub use catalog::GrokCatalogAdapter;
pub use doctor::GrokVersionAdapter;
pub use ferrohost_grok_terminal::{GROK_DIRECTORY_TRUST_PROMPT, GrokTerminalAdapter};
pub use mcp::GrokMcpAdapter;
