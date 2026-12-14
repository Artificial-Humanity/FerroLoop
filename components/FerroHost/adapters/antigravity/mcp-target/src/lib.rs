//! Antigravity MCP target and native server fields.

use ferrohost_contracts::{
    McpConfig, McpConfigValue, McpEnvValue, McpHeaderValue, McpProjectLayout, McpProjectTarget,
    McpServer,
};

/// Default user MCP file, relative to the caller's selected home.
pub const DEFAULT_HOME_MCP_PATH: &str = ".gemini/antigravity-cli/mcp_config.json";

pub const PROJECT_MCP_TARGET: McpProjectTarget = McpProjectTarget {
    vendor_id: "antigravity",
    title: "Antigravity",
    path: ".agents/mcp_config.json",
    layout: McpProjectLayout::Json {
        servers_key: "mcpServers",
        default_top: &[],
    },
};

/// Render the native fields of one server in the project target.
pub fn render_project_server(server: McpServer<'_>) -> Result<McpConfig<'_>, String> {
    use McpConfigValue::{List, Map, Text};

    match server {
        McpServer::Stdio { command, args, env } => {
            let mut fields = vec![("command", Text(command))];
            if !args.is_empty() {
                fields.push(("args", List(args.iter().map(String::as_str).collect())));
            }
            let mut literals = Vec::new();
            for (key, value) in env {
                match value {
                    McpEnvValue::Literal(value) => literals.push((key, value.into())),
                    McpEnvValue::Secret(var) if var == key => {}
                    McpEnvValue::Secret(var) => {
                        return Err(format!(
                            "`env.{key}` reads the variable `{var}`, but a stdio server \
                             inherits Antigravity's environment, so a secret cannot be \
                             read under another name"
                        ));
                    }
                }
            }
            if !literals.is_empty() {
                fields.push(("env", Map(literals)));
            }
            Ok(fields)
        }
        McpServer::Http { url, headers } => {
            let mut fields = vec![("serverUrl", Text(url))];
            let mut literals = Vec::new();
            for (header, value) in headers {
                match value {
                    McpHeaderValue::Literal(value) => literals.push((header, value.into())),
                    McpHeaderValue::Secret { .. } => {
                        return Err(format!(
                            "the header `{header}` is a secret, and Antigravity expands no \
                             `${{…}}` in a header, so a secret header cannot reach the server"
                        ));
                    }
                }
            }
            if !literals.is_empty() {
                fields.push(("headers", Map(literals)));
            }
            Ok(fields)
        }
        McpServer::Sse { .. } => Err(
            "Antigravity does not support the legacy SSE transport; only a streamable \
             HTTP endpoint or a stdio server"
                .into(),
        ),
    }
}
