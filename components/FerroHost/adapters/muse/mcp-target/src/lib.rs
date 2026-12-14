//! Muse MCP target and native server fields.

use ferrohost_contracts::{McpConfig, McpProjectLayout, McpProjectTarget, McpServer};
use ferrohost_mcp_rendering::render_json_mcp_servers;

/// Default user MCP file, relative to the caller's selected home.
pub const DEFAULT_HOME_MCP_PATH: &str = ".config/muse/settings.json";

/// Historical direct installer group. Its entries can coexist with the
/// ordinary project target's `mcp_servers` group.
pub const LEGACY_BOOTSTRAP_SERVERS_KEY: &str = "mcpServers";

pub const PROJECT_MCP_TARGET: McpProjectTarget = McpProjectTarget {
    vendor_id: "muse",
    title: "Muse",
    path: ".muse/settings.json",
    layout: McpProjectLayout::Json {
        servers_key: "mcp_servers",
        default_top: &[("schema_version", "1")],
    },
};

/// Render the native fields of one server in the project target.
pub fn render_project_server(server: McpServer<'_>) -> Result<McpConfig<'_>, String> {
    Ok(render_json_mcp_servers(server))
}
