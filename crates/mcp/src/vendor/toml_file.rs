//! The project MCP TOML editor shared by Codex and Grok.

use super::{FileRefusal, Rendered};
use ferrohost_contracts::{McpConfig, McpConfigValue};
use std::path::Path;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

pub(super) fn render(servers_key: &str, name: &str, fields: McpConfig<'_>) -> Rendered {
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
    Rendered {
        text: alone(servers_key, name, &Item::Table(table)),
    }
}

/// One entry as a file of its own: `[mcp_servers.<name>]` and its body,
/// without what stands above its header. This is both what fl writes and
/// what it reads back, so the two can be compared.
fn alone(servers_key: &str, name: &str, entry: &Item) -> String {
    let mut entry = entry.clone();
    if let Item::Table(t) = &mut entry {
        t.decor_mut().clear();
    }
    let mut servers = Table::new();
    servers.set_implicit(true);
    servers.insert(name, entry);
    let mut doc = DocumentMut::new();
    doc.insert(servers_key, Item::Table(servers));
    doc.to_string()
}

#[derive(Debug, Clone)]
pub(super) struct TomlFile {
    doc: DocumentMut,
    servers_key: &'static str,
}

pub(super) fn open(
    path: &Path,
    bytes: Option<&[u8]>,
    servers_key: &'static str,
) -> Result<TomlFile, FileRefusal> {
    let Some(bytes) = bytes else {
        return Ok(TomlFile {
            doc: DocumentMut::new(),
            servers_key,
        });
    };
    let refuse = |problem: String| FileRefusal {
        path: path.to_path_buf(),
        problem,
        next: "Fix it by hand, then run `fl mcp sync` again".into(),
    };
    let text =
        std::str::from_utf8(bytes).map_err(|e| refuse(format!("it is not valid TOML ({e})")))?;
    // The parser's own message quotes the line; a line can hold a value, so
    // only its line number and message are shown.
    let doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        let at = e.span().map_or(0, |s| s.start);
        let line = text[..at].matches('\n').count() + 1;
        refuse(format!(
            "it is not valid TOML (line {line}: {})",
            e.message().trim_end()
        ))
    })?;
    if doc.get(servers_key).is_some_and(|item| !item.is_table()) {
        return Err(refuse(format!("`{servers_key}` is not a table")));
    }
    Ok(TomlFile { doc, servers_key })
}

impl TomlFile {
    fn servers(&self) -> Option<&Table> {
        self.doc.get(self.servers_key).and_then(Item::as_table)
    }

    /// `mcp_servers`, added with no header of its own when the file has none.
    fn servers_mut(&mut self) -> &mut Table {
        if !self.doc.contains_key(self.servers_key) {
            let mut servers = Table::new();
            servers.set_implicit(true);
            self.doc.insert(self.servers_key, Item::Table(servers));
        }
        self.doc[self.servers_key]
            .as_table_mut()
            .expect("checked when the file was read")
    }

    pub(super) fn names(&self) -> Vec<String> {
        let servers = self.servers().into_iter();
        servers
            .flat_map(|s| s.iter().map(|(name, _)| name.to_string()))
            .collect()
    }

    pub(super) fn entry(&self, name: &str) -> Option<Vec<u8>> {
        let entry = self.servers()?.get(name)?;
        Some(alone(self.servers_key, name, entry).into_bytes())
    }

    pub(super) fn set(&mut self, name: &str, entry: &Rendered) {
        let mut doc: DocumentMut = entry.text.parse().expect("fl renders valid TOML");
        let mut new = std::mem::take(&mut doc[self.servers_key][name])
            .into_table()
            .expect("fl renders a table");
        let first = self.doc.as_table().is_empty();
        let servers = self.servers_mut();
        match servers.get(name) {
            // In place, under the same lines above it.
            Some(Item::Table(old)) => {
                new.set_position(old.position());
                *new.decor_mut() = old.decor().clone();
            }
            // Last among the servers, a blank line above it.
            _ => {
                new.set_position(None);
                new.decor_mut().set_prefix(if first { "" } else { "\n" });
            }
        }
        servers.insert(name, Item::Table(new));
    }

    pub(super) fn remove(&mut self, name: &str) -> bool {
        let servers = self
            .doc
            .get_mut(self.servers_key)
            .and_then(Item::as_table_mut);
        servers.is_some_and(|s| s.remove(name).is_some())
    }

    pub(super) fn to_bytes(&self) -> Vec<u8> {
        self.doc.to_string().into_bytes()
    }
}
