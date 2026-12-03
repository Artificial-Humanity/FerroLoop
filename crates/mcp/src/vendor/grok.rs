//! Grok's project target and shared TOML editor. FerroHost supplies its server fields.

use super::codex::alone;
use super::{FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal};
use super::{command, env, headers, open_project, refuse, url};
use crate::McpError;
use crate::catalog::{EnvValue, HeaderValue, Server, Transport, VendorName};
use ferrohost_contracts::{Mcp, McpConfigValue, McpEnvValue, McpHeaderValue, McpServer};
use ferrohost_grok_mcp_target::PROJECT_MCP_TARGET;
use std::path::Path;
use std::sync::OnceLock;
use toml_edit::{Array, InlineTable, Item, Table, Value};

static ADAPTER: OnceLock<&'static dyn Mcp> = OnceLock::new();

/// Installs the project MCP renderer once, before the application plans enabled Grok servers.
pub fn install_grok_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    if adapter.vendor_id() != PROJECT_MCP_TARGET.vendor_id
        || adapter.config_targets() != [PROJECT_MCP_TARGET.path]
    {
        return Err("the Grok MCP renderer does not match the Grok project target");
    }
    ADAPTER
        .set(adapter)
        .map_err(|_| "the Grok MCP renderer is already installed")
}

pub(crate) fn grok_mcp_adapter() -> Result<&'static dyn Mcp, McpError> {
    ADAPTER.get().copied().ok_or(McpError::MissingRenderer {
        vendor: PROJECT_MCP_TARGET.title,
    })
}

pub struct Grok;

impl Vendor for Grok {
    fn name(&self) -> VendorName {
        VendorName::Grok
    }

    fn title(&self) -> &'static str {
        PROJECT_MCP_TARGET.title
    }

    fn target(&self) -> &'static str {
        PROJECT_MCP_TARGET.path
    }

    fn render(&self, name: &str, server: &Server) -> Result<Rendered, VendorRefusal> {
        let adapter = grok_mcp_adapter()
            .map_err(|error| refuse(VendorName::Grok, name, error.to_string()))?;
        let fields = adapter
            .write_config(mcp_server(server))
            .map_err(|reason| refuse(VendorName::Grok, name, reason))?;
        let mut table = Table::new();
        for (key, field) in fields {
            let value = match field {
                McpConfigValue::Text(text) => Value::from(text),
                McpConfigValue::List(values) => Value::Array(values.into_iter().collect::<Array>()),
                McpConfigValue::Map(values) => {
                    Value::InlineTable(values.into_iter().collect::<InlineTable>())
                }
            };
            table.insert(key, Item::Value(value));
        }
        Ok(Rendered {
            text: alone(
                PROJECT_MCP_TARGET.layout.servers_key(),
                name,
                &Item::Table(table),
            ),
        })
    }

    fn open(&self, path: &Path, bytes: Option<&[u8]>) -> Result<VendorFile, FileRefusal> {
        open_project(PROJECT_MCP_TARGET, path, bytes)
    }
}

fn mcp_server(server: &Server) -> McpServer<'_> {
    match server.transport {
        Transport::Stdio => McpServer::Stdio {
            command: command(server),
            args: server.args.as_deref().unwrap_or_default(),
            env: env(server)
                .map(|(key, value)| {
                    let value = match value {
                        EnvValue::Literal(value) => McpEnvValue::Literal(value),
                        EnvValue::Secret { env } => {
                            McpEnvValue::Secret(env.as_deref().unwrap_or(key))
                        }
                    };
                    (key.as_str(), value)
                })
                .collect(),
        },
        Transport::Http | Transport::Sse => {
            let headers = headers(server)
                .map(|(key, value)| {
                    let value = match value {
                        HeaderValue::Literal(value) => McpHeaderValue::Literal(value),
                        HeaderValue::Secret { env, scheme } => McpHeaderValue::Secret {
                            env,
                            scheme: scheme.as_deref(),
                        },
                    };
                    (key.as_str(), value)
                })
                .collect();
            let url = url(server);
            match server.transport {
                Transport::Http => McpServer::Http { url, headers },
                Transport::Sse => McpServer::Sse { url, headers },
                Transport::Stdio => unreachable!(),
            }
        }
    }
}
