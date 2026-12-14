//! Muse's project MCP server fields in `mcp_servers` in `.muse/settings.json`.

use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};
use ferrohost_muse_mcp_target::{PROJECT_MCP_TARGET, render_project_server};

#[derive(Debug)]
pub struct MuseMcpAdapter;

impl Adapter for MuseMcpAdapter {
    fn vendor_id(&self) -> &'static str {
        PROJECT_MCP_TARGET.vendor_id
    }
}

impl Mcp for MuseMcpAdapter {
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
    fn stdio_uses_ordered_literal_values_and_same_name_or_renamed_references() {
        assert_eq!(MuseMcpAdapter.vendor_id(), "muse");
        assert_eq!(MuseMcpAdapter.config_targets(), [".muse/settings.json"]);
        let args = ["-y".into(), "tool".into()];
        let config = MuseMcpAdapter
            .write_config(McpServer::Stdio {
                command: "npx",
                args: &args,
                env: vec![
                    ("Z_MODE", McpEnvValue::Literal("debug")),
                    ("API_TOKEN", McpEnvValue::Secret("API_TOKEN")),
                    ("A_TOKEN", McpEnvValue::Secret("OTHER_TOKEN")),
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
                        ("API_TOKEN", "${API_TOKEN}".into()),
                        ("A_TOKEN", "${OTHER_TOKEN}".into()),
                    ])
                ),
            ]
        );
    }

    #[test]
    fn remote_transport_and_header_templates_are_native_fields() {
        let url = "https://mcp.example.com";
        let headers = || {
            vec![
                ("X-Client", McpHeaderValue::Literal("fl")),
                (
                    "X-Token",
                    McpHeaderValue::Secret {
                        env: "API_TOKEN",
                        scheme: None,
                    },
                ),
                (
                    "Authorization",
                    McpHeaderValue::Secret {
                        env: "AUTH_TOKEN",
                        scheme: Some("bEaReR"),
                    },
                ),
            ]
        };
        let http = McpServer::Http {
            url,
            headers: headers(),
        };
        let sse = McpServer::Sse {
            url,
            headers: headers(),
        };
        for (transport, server) in [("http", http), ("sse", sse)] {
            assert_eq!(
                MuseMcpAdapter.write_config(server).unwrap(),
                [
                    ("type", Text(transport)),
                    ("url", Text(url)),
                    (
                        "headers",
                        Map(vec![
                            ("X-Client", "fl".into()),
                            ("X-Token", "${API_TOKEN}".into()),
                            ("Authorization", "bEaReR ${AUTH_TOKEN}".into()),
                        ])
                    ),
                ]
            );
        }
    }

    #[test]
    fn empty_optional_fields_are_omitted() {
        let stdio = McpServer::Stdio {
            command: "tool",
            args: &[],
            env: vec![],
        };
        assert_eq!(
            MuseMcpAdapter.write_config(stdio).unwrap(),
            [("command", Text("tool"))]
        );
        let http = McpServer::Http {
            url: "https://mcp.example.com",
            headers: vec![],
        };
        assert_eq!(
            MuseMcpAdapter.write_config(http).unwrap(),
            [
                ("type", Text("http")),
                ("url", Text("https://mcp.example.com"))
            ]
        );
    }
}
