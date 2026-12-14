//! Grok's project MCP server fields in `[mcp_servers.<name>]`.

use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};
use ferrohost_grok_mcp_target::{PROJECT_MCP_TARGET, render_project_server};

#[derive(Debug)]
pub struct GrokMcpAdapter;

impl Adapter for GrokMcpAdapter {
    fn vendor_id(&self) -> &'static str {
        PROJECT_MCP_TARGET.vendor_id
    }
}

impl Mcp for GrokMcpAdapter {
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
    fn stdio_keeps_arguments_and_variables_in_input_order() {
        let args = ["-y".into(), "tools".into()];
        let config = GrokMcpAdapter
            .write_config(McpServer::Stdio {
                command: "npx",
                args: &args,
                env: vec![
                    ("Z_MODE", McpEnvValue::Literal("z")),
                    ("Z_TOKEN", McpEnvValue::Secret("Z_TOKEN")),
                    ("A_MODE", McpEnvValue::Literal("a")),
                    ("A_TOKEN", McpEnvValue::Secret("A_TOKEN")),
                ],
            })
            .unwrap();
        assert_eq!(
            config,
            [
                ("command", Text("npx")),
                ("args", List(vec!["-y", "tools"])),
                (
                    "env",
                    Map(vec![("Z_MODE", "z".into()), ("A_MODE", "a".into())])
                ),
                ("env_vars", List(vec!["Z_TOKEN", "A_TOKEN"])),
            ]
        );
    }

    #[test]
    fn http_keeps_whole_header_and_bearer_secrets_as_variable_names() {
        let config = GrokMcpAdapter
            .write_config(McpServer::Http {
                url: "https://mcp.example.com",
                headers: vec![
                    ("X-Client", McpHeaderValue::Literal("fl")),
                    (
                        "X-Token",
                        McpHeaderValue::Secret {
                            env: "API_TOKEN",
                            scheme: None,
                        },
                    ),
                    (
                        "authorization",
                        McpHeaderValue::Secret {
                            env: "AUTH_TOKEN",
                            scheme: Some("bEaReR"),
                        },
                    ),
                ],
            })
            .unwrap();
        assert_eq!(
            config,
            [
                ("url", Text("https://mcp.example.com")),
                ("bearer_token_env_var", Text("AUTH_TOKEN")),
                ("http_headers", Map(vec![("X-Client", "fl".into())])),
                (
                    "env_http_headers",
                    Map(vec![("X-Token", "API_TOKEN".into())])
                ),
            ]
        );
    }

    #[test]
    fn absent_optional_fields_are_omitted() {
        let config = GrokMcpAdapter
            .write_config(McpServer::Stdio {
                command: "tool",
                args: &[],
                env: vec![],
            })
            .unwrap();
        assert_eq!(config, [("command", Text("tool"))]);
    }

    #[test]
    fn unsupported_secret_and_sse_refusals_keep_their_clauses() {
        let cases = [
            (
                McpServer::Stdio {
                    command: "tool",
                    args: &[],
                    env: vec![("GITHUB_TOKEN", McpEnvValue::Secret("GH_PAT"))],
                },
                "`env.GITHUB_TOKEN` reads the variable `GH_PAT`, and Grok forwards a secret variable under its own name",
            ),
            (
                McpServer::Sse {
                    url: "https://mcp.example.com",
                    headers: vec![],
                },
                "Grok connects to streamable HTTP servers only, not SSE",
            ),
            (
                McpServer::Http {
                    url: "https://mcp.example.com",
                    headers: vec![(
                        "Authorization",
                        McpHeaderValue::Secret {
                            env: "AUTH_TOKEN",
                            scheme: Some("Basic"),
                        },
                    )],
                },
                "the secret header `Authorization` has the scheme `Basic`, and Grok sends a secret header either whole or as `Authorization: Bearer`",
            ),
        ];
        for (server, reason) in cases {
            assert_eq!(GrokMcpAdapter.write_config(server).unwrap_err(), reason);
        }
    }
}
