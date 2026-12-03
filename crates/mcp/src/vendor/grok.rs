//! Grok's project target and shared TOML editor. FerroHost supplies its server fields.

use super::codex::alone;
use super::native::GROK;
use super::open_project;
use super::{FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal};
use crate::catalog::{Server, VendorName};
use ferrohost_contracts::McpConfigValue;
use ferrohost_grok_mcp_target::PROJECT_MCP_TARGET;
use std::path::Path;
use toml_edit::{Array, InlineTable, Item, Table, Value};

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
        let fields = GROK.render(name, server)?;
        let mut table = Table::new();
        for (key, field) in fields {
            let value = match field {
                McpConfigValue::Text(text) => Value::from(text),
                McpConfigValue::List(values) => Value::Array(values.into_iter().collect::<Array>()),
                McpConfigValue::Map(values) => Value::InlineTable(
                    values
                        .into_iter()
                        .map(|(key, value)| (key, Value::from(value.as_ref())))
                        .collect::<InlineTable>(),
                ),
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
