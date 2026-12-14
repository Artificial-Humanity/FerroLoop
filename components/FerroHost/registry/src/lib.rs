//! Stock native adapter factories for callers that compose FerroHost contracts.

use std::sync::Arc;

use ferrohost_contracts::{AttemptDialectRegistry, TerminalLaunch};

/// Native dialects for standalone attempts and workflow steps.
pub fn default_attempt_dialects() -> AttemptDialectRegistry {
    let mut registry = AttemptDialectRegistry::default();
    registry.register(Arc::new(
        ferrohost_antigravity_attempt::AntigravityAttemptDialect,
    ));
    registry.register(Arc::new(ferrohost_claude_attempt::ClaudeAttemptDialect));
    registry.register(Arc::new(ferrohost_codex_attempt::CodexAttemptDialect));
    registry.register(Arc::new(ferrohost_grok_attempt::GrokAttemptDialect));
    registry.register(Arc::new(ferrohost_muse_attempt::MuseAttemptDialect));
    registry
}

/// Native terminal implementations for the executable's Wire CLI registry.
pub fn default_terminal_adapters() -> impl IntoIterator<Item = Arc<dyn TerminalLaunch>> {
    [
        Arc::new(ferrohost_adapter_antigravity::AntigravityTerminalAdapter)
            as Arc<dyn TerminalLaunch>,
        Arc::new(ferrohost_codex_terminal::CodexTerminalAdapter),
        Arc::new(ferrohost_adapter_grok::GrokTerminalAdapter),
        Arc::new(ferrohost_adapter_muse::MuseTerminalAdapter),
        Arc::new(ferrohost_adapter_ollama::OllamaTerminalAdapter),
        Arc::new(ferrohost_adapter_lemonade::LemonadeTerminalAdapter::new(
            |name| std::env::var_os(name),
        )),
    ]
}

/// Codex project MCP renderer shared by the executable's MCP commands and Hub.
pub fn default_codex_mcp_adapter() -> &'static ferrohost_adapter_codex::CodexMcpAdapter {
    &ferrohost_adapter_codex::CodexMcpAdapter
}

/// Project MCP renderer shared by the executable's MCP commands and Hub.
pub fn default_claude_mcp_adapter() -> &'static ferrohost_adapter_claude::ClaudeMcpAdapter {
    &ferrohost_adapter_claude::ClaudeMcpAdapter
}

/// Project MCP renderer shared by the executable's MCP commands and Hub.
pub fn default_antigravity_mcp_adapter()
-> &'static ferrohost_adapter_antigravity::AntigravityMcpAdapter {
    &ferrohost_adapter_antigravity::AntigravityMcpAdapter
}

/// Project MCP renderer shared by the executable's MCP commands and Hub.
pub fn default_grok_mcp_adapter() -> &'static ferrohost_adapter_grok::GrokMcpAdapter {
    &ferrohost_adapter_grok::GrokMcpAdapter
}

/// Project MCP renderer shared by the executable's MCP commands and Hub.
pub fn default_muse_mcp_adapter() -> &'static ferrohost_adapter_muse::MuseMcpAdapter {
    &ferrohost_adapter_muse::MuseMcpAdapter
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrohost_contracts::Adapter;

    #[test]
    fn stock_terminal_and_attempt_defaults_keep_their_vendor_coverage() {
        let terminal_ids: Vec<_> = default_terminal_adapters()
            .into_iter()
            .map(|adapter| adapter.vendor_id())
            .collect();
        assert_eq!(
            terminal_ids,
            ["antigravity", "codex", "grok", "muse", "ollama", "lemonade"]
        );

        let attempts = default_attempt_dialects();
        for vendor in ["antigravity", "claude", "codex", "grok", "muse"] {
            assert_eq!(attempts.lookup(vendor).unwrap().vendor_id(), vendor);
        }
        for vendor in ["ollama", "lemonade", "unknown"] {
            assert!(attempts.lookup(vendor).is_none(), "{vendor}");
        }
    }

    #[test]
    fn stock_mcp_defaults_return_concrete_native_renderers() {
        let antigravity: &ferrohost_adapter_antigravity::AntigravityMcpAdapter =
            default_antigravity_mcp_adapter();
        let claude: &ferrohost_adapter_claude::ClaudeMcpAdapter = default_claude_mcp_adapter();
        let codex: &ferrohost_adapter_codex::CodexMcpAdapter = default_codex_mcp_adapter();
        let grok: &ferrohost_adapter_grok::GrokMcpAdapter = default_grok_mcp_adapter();
        let muse: &ferrohost_adapter_muse::MuseMcpAdapter = default_muse_mcp_adapter();
        assert_eq!(
            [
                antigravity.vendor_id(),
                claude.vendor_id(),
                codex.vendor_id(),
                grok.vendor_id(),
                muse.vendor_id()
            ],
            ["antigravity", "claude", "codex", "grok", "muse"],
        );
    }
}
