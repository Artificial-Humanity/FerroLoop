use ferrohost_adapter_codex::CodexCatalogAdapter as NativeCatalog;
use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, Provenance, VendorAdapterError,
    VendorCatalog,
};

use crate::catalog_common::{ReportSource, log_parse_report, permission_modes_for, presets_for};

/// The native Codex catalog with FerroLoop permissions and parse diagnostics.
#[derive(Debug)]
pub(crate) struct CodexCatalogAdapter(NativeCatalog);

impl Default for CodexCatalogAdapter {
    fn default() -> Self {
        Self(NativeCatalog::with_parse_report(|report| {
            log_parse_report("codex", report, ReportSource::CacheFile);
        }))
    }
}

impl Adapter for CodexCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        self.0.vendor_id()
    }
}

impl Catalog for CodexCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        self.0.descriptor()
    }

    fn built_in(&self) -> VendorCatalog {
        with_permissions(self.0.built_in())
    }

    fn catalog(&self, context: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        self.0.catalog(context).map(with_permissions)
    }

    fn reads_vendor_files(&self) -> bool {
        self.0.reads_vendor_files()
    }
}

fn with_permissions(mut catalog: VendorCatalog) -> VendorCatalog {
    catalog.permission_modes = permission_modes_for(Vendor::Codex);
    catalog.permission_presets = presets_for(Vendor::Codex);
    catalog.permission_source = Provenance::built_in();
    catalog
}
