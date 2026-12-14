//! Codex project MCP target and native server fields.

use ferrohost_contracts::{McpConfig, McpProjectLayout, McpProjectTarget, McpServer};
use ferrohost_mcp_rendering::render_mcp_servers;

pub const PROJECT_MCP_TARGET: McpProjectTarget = McpProjectTarget {
    vendor_id: "codex",
    title: "Codex",
    path: ".codex/config.toml",
    layout: McpProjectLayout::Toml {
        servers_key: "mcp_servers",
    },
};

/// Render the native fields of one server in the project target.
pub fn render_project_server(server: McpServer<'_>) -> Result<McpConfig<'_>, String> {
    render_mcp_servers(PROJECT_MCP_TARGET.title, server)
}
