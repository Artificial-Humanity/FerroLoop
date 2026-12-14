//! Claude Code's project MCP server fields in `mcpServers` in `.mcp.json`.

use ferrohost_claude_mcp_target::{PROJECT_MCP_TARGET, render_project_server};
use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};

#[derive(Debug)]
pub struct ClaudeMcpAdapter;

impl Adapter for ClaudeMcpAdapter {
    fn vendor_id(&self) -> &'static str {
        PROJECT_MCP_TARGET.vendor_id
    }
}

impl Mcp for ClaudeMcpAdapter {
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
    use ferrohost_contracts::{McpConfigValue, McpEnvValue, McpHeaderValue};
    use std::borrow::Cow;

    #[test]
    fn project_fields_keep_literals_borrowed_and_render_secret_references() {
        let adapter = ClaudeMcpAdapter;
        assert_eq!(adapter.vendor_id(), "claude");
        assert_eq!(adapter.config_targets(), [".mcp.json"]);
        let args = ["--stdio".into()];
        let config = adapter
            .write_config(McpServer::Stdio {
                command: "tool",
                args: &args,
                env: vec![
                    ("Z_MODE", McpEnvValue::Literal("debug")),
                    ("A_TOKEN", McpEnvValue::Secret("ACTUAL_TOKEN")),
                ],
            })
            .unwrap();
        use McpConfigValue::{List, Map, Text};
        assert_eq!(
            config,
            [
                ("command", Text("tool")),
                ("args", List(vec!["--stdio"])),
                (
                    "env",
                    Map(vec![
                        ("Z_MODE", Cow::Borrowed("debug")),
                        ("A_TOKEN", Cow::Owned("${ACTUAL_TOKEN}".into())),
                    ])
                ),
            ]
        );
        let Map(env) = &config[2].1 else {
            panic!("Claude stdio environment must be a map");
        };
        assert!(matches!(env[0].1, Cow::Borrowed("debug")));
        assert!(matches!(env[1].1, Cow::Owned(_)));

        let config = adapter
            .write_config(McpServer::Sse {
                url: "https://mcp.example.test/events",
                headers: vec![
                    ("X-Client", McpHeaderValue::Literal("fl")),
                    (
                        "Authorization",
                        McpHeaderValue::Secret {
                            env: "ACTUAL_TOKEN",
                            scheme: Some("bEaReR"),
                        },
                    ),
                ],
            })
            .unwrap();
        assert_eq!(
            config,
            [
                ("type", Text("sse")),
                ("url", Text("https://mcp.example.test/events")),
                (
                    "headers",
                    Map(vec![
                        ("X-Client", Cow::Borrowed("fl")),
                        ("Authorization", Cow::Owned("bEaReR ${ACTUAL_TOKEN}".into())),
                    ])
                ),
            ]
        );
    }
}
