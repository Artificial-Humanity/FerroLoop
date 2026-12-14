//! Codex's project MCP server fields in `[mcp_servers.<name>]`.

use ferrohost_codex_mcp_target::{PROJECT_MCP_TARGET, render_project_server};
use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};

#[derive(Debug)]
pub struct CodexMcpAdapter;

impl Adapter for CodexMcpAdapter {
    fn vendor_id(&self) -> &'static str {
        PROJECT_MCP_TARGET.vendor_id
    }
}

impl Mcp for CodexMcpAdapter {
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

    #[test]
    fn project_config_keeps_order_types_and_secret_references() {
        use McpConfigValue::{List, Map, Text};

        let adapter = CodexMcpAdapter;
        assert_eq!(adapter.vendor_id(), "codex");
        assert_eq!(adapter.config_targets(), [".codex/config.toml"]);

        let args = [String::from("a\"b"), String::from("line\nbreak")];
        let stdio = adapter
            .write_config(McpServer::Stdio {
                command: r"C:\path\tool",
                args: &args,
                env: vec![
                    ("Z_MODE", McpEnvValue::Literal("last")),
                    ("A_MODE", McpEnvValue::Literal("first")),
                    ("TOKEN", McpEnvValue::Secret("TOKEN")),
                ],
            })
            .unwrap();
        assert_eq!(
            stdio,
            [
                ("command", Text(r"C:\path\tool")),
                ("args", List(vec!["a\"b", "line\nbreak"])),
                (
                    "env",
                    Map(vec![("Z_MODE", "last".into()), ("A_MODE", "first".into())])
                ),
                ("env_vars", List(vec!["TOKEN"])),
            ]
        );

        let http = adapter
            .write_config(McpServer::Http {
                url: "https://mcp.example.com",
                headers: vec![
                    ("X-Client", McpHeaderValue::Literal("fl")),
                    (
                        "X-Token",
                        McpHeaderValue::Secret {
                            env: "HTTP_TOKEN",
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
            http,
            [
                ("url", Text("https://mcp.example.com")),
                ("bearer_token_env_var", Text("AUTH_TOKEN")),
                ("http_headers", Map(vec![("X-Client", "fl".into())])),
                (
                    "env_http_headers",
                    Map(vec![("X-Token", "HTTP_TOKEN".into())])
                ),
            ]
        );
    }

    #[test]
    fn sse_refusal_names_codex() {
        let reason = CodexMcpAdapter
            .write_config(McpServer::Sse {
                url: "https://mcp.example.com/sse",
                headers: vec![],
            })
            .unwrap_err();
        assert_eq!(
            reason,
            "Codex connects to streamable HTTP servers only, not SSE"
        );
    }

    #[test]
    fn secret_only_stdio_omits_optional_fields() {
        use McpConfigValue::{List, Text};

        let fields = CodexMcpAdapter
            .write_config(McpServer::Stdio {
                command: "files-mcp",
                args: &[],
                env: vec![("FILES_TOKEN", McpEnvValue::Secret("FILES_TOKEN"))],
            })
            .unwrap();
        assert_eq!(
            fields,
            [
                ("command", Text("files-mcp")),
                ("env_vars", List(vec!["FILES_TOKEN"])),
            ]
        );
    }

    #[test]
    fn unsupported_secret_forms_preserve_codex_refusal_text() {
        let error = CodexMcpAdapter
            .write_config(McpServer::Stdio {
                command: "files-mcp",
                args: &[],
                env: vec![("GITHUB_TOKEN", McpEnvValue::Secret("GH_PAT"))],
            })
            .unwrap_err();
        assert_eq!(
            error,
            "`env.GITHUB_TOKEN` reads the variable `GH_PAT`, and Codex forwards a secret \
             variable under its own name"
        );

        for (header, scheme) in [("Authorization", "Token"), ("X-Auth", "Bearer")] {
            let error = CodexMcpAdapter
                .write_config(McpServer::Http {
                    url: "https://mcp.example.com/mcp",
                    headers: vec![(
                        header,
                        McpHeaderValue::Secret {
                            env: "T",
                            scheme: Some(scheme),
                        },
                    )],
                })
                .unwrap_err();
            assert_eq!(
                error,
                format!(
                    "the secret header `{header}` has the scheme `{scheme}`, and Codex sends a \
                     secret header either whole or as `Authorization: Bearer`"
                )
            );
        }
    }
}
