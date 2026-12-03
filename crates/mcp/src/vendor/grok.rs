//! Grok's project target and shared TOML editor. FerroHost supplies its server fields.

use super::native::GROK;
use super::{FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal};
use super::{open_project, toml_file};
use crate::catalog::{Server, VendorName};
use ferrohost_grok_mcp_target::PROJECT_MCP_TARGET;
use std::path::Path;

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
        Ok(toml_file::render(
            PROJECT_MCP_TARGET.layout.servers_key(),
            name,
            fields,
        ))
    }

    fn open(&self, path: &Path, bytes: Option<&[u8]>) -> Result<VendorFile, FileRefusal> {
        open_project(PROJECT_MCP_TARGET, path, bytes)
    }
}
