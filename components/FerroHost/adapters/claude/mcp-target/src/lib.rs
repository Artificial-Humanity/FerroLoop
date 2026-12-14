//! Claude Code MCP target and native server fields.

use ferrohost_contracts::{McpConfig, McpProjectLayout, McpProjectTarget, McpServer};
use ferrohost_mcp_rendering::render_json_mcp_servers;

/// Default user MCP file, relative to the caller's selected home.
pub const DEFAULT_HOME_MCP_PATH: &str = ".claude.json";

pub const PROJECT_MCP_TARGET: McpProjectTarget = McpProjectTarget {
    vendor_id: "claude",
    title: "Claude Code",
    path: ".mcp.json",
    layout: McpProjectLayout::Json {
        servers_key: "mcpServers",
        default_top: &[],
    },
};

/// Render the native fields of one server in the project target.
pub fn render_project_server(server: McpServer<'_>) -> Result<McpConfig<'_>, String> {
    Ok(render_json_mcp_servers(server))
}
