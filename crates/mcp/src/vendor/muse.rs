//! Muse's project target and shared JSON editor. FerroHost supplies its server fields.

use super::native::MUSE;
use super::{Fields, FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal};
use super::{json, open_project};
use crate::catalog::{Server, VendorName};
use ferrohost_muse_mcp_target::PROJECT_MCP_TARGET;
use std::path::Path;

pub struct Muse;

impl Vendor for Muse {
    fn name(&self) -> VendorName {
        VendorName::Muse
    }

    fn title(&self) -> &'static str {
        PROJECT_MCP_TARGET.title
    }

    fn target(&self) -> &'static str {
        PROJECT_MCP_TARGET.path
    }

    fn render(&self, name: &str, server: &Server) -> Result<Rendered, VendorRefusal> {
        let fields = Fields::from(MUSE.render(name, server)?);
        Ok(json::render(&fields.0))
    }

    fn open(&self, path: &Path, bytes: Option<&[u8]>) -> Result<VendorFile, FileRefusal> {
        open_project(PROJECT_MCP_TARGET, path, bytes)
    }
}
