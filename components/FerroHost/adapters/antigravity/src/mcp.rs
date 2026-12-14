//! Antigravity's project MCP fields in `mcpServers` in `.agents/mcp_config.json`.
//! Stdio servers inherit Antigravity's environment and remote headers are literal.

use ferrohost_antigravity_mcp_target::{PROJECT_MCP_TARGET, render_project_server};
use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};

#[derive(Debug)]
pub struct AntigravityMcpAdapter;

impl Adapter for AntigravityMcpAdapter {
    fn vendor_id(&self) -> &'static str {
        PROJECT_MCP_TARGET.vendor_id
    }
}

impl Mcp for AntigravityMcpAdapter {
    fn config_targets(&self) -> &'static [&'static str] {
        &[PROJECT_MCP_TARGET.path]
    }

    fn write_config<'a>(&self, server: McpServer<'a>) -> Result<McpConfig<'a>, String> {
        render_project_server(server)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use McpConfigValue::{List, Map, Text};
    use ferrohost_contracts::{McpConfigValue, McpEnvValue, McpHeaderValue};

    #[test]
    fn stdio_keeps_literal_order_and_inherits_same_name_secrets() {
        let adapter = AntigravityMcpAdapter;
        assert_eq!(adapter.vendor_id(), "antigravity");
        assert_eq!(adapter.config_targets(), [".agents/mcp_config.json"]);
        let args = ["-y".into(), "tool".into()];
        let config = adapter
            .write_config(McpServer::Stdio {
                command: "npx",
                args: &args,
                env: vec![
                    ("Z_MODE", McpEnvValue::Literal("debug")),
                    ("TOKEN", McpEnvValue::Secret("TOKEN")),
                    ("A_MODE", McpEnvValue::Literal("compact")),
                ],
            })
            .unwrap();
        assert_eq!(
            config,
            [
                ("command", Text("npx")),
                ("args", List(vec!["-y", "tool"])),
                (
                    "env",
                    Map(vec![
                        ("Z_MODE", "debug".into()),
                        ("A_MODE", "compact".into())
                    ])
                ),
            ]
        );
    }

    #[test]
    fn http_refuses_secret_headers_without_rendering_a_reference() {
        let error = AntigravityMcpAdapter
            .write_config(McpServer::Http {
                url: "https://mcp.example.com",
                headers: vec![(
                    "Authorization",
                    McpHeaderValue::Secret {
                        env: "TOKEN",
                        scheme: Some("Bearer"),
                    },
                )],
            })
            .unwrap_err();
        assert_eq!(
            error,
            "the header `Authorization` is a secret, and Antigravity expands no \
             `${…}` in a header, so a secret header cannot reach the server"
        );
    }
}
