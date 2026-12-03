use ferrohost_adapter_grok::GrokCatalogAdapter as NativeCatalog;
use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ModelContextLookup, VendorAdapterError,
    VendorCatalog,
};

use crate::catalog_common::{
    ReportSource, default_presets, log_parse_report, permission_modes_for,
};

/// The native Grok catalog with FerroLoop permissions and parse diagnostics.
#[derive(Debug)]
pub(crate) struct GrokCatalogAdapter(NativeCatalog);

impl Default for GrokCatalogAdapter {
    fn default() -> Self {
        Self(NativeCatalog::with_parse_report(|report| {
            log_parse_report("grok", report, ReportSource::CacheFile);
        }))
    }
}

impl Adapter for GrokCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        self.0.vendor_id()
    }
}

impl Catalog for GrokCatalogAdapter {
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

    fn lookup_model_context(
        &self,
        model_id: &str,
        read_cache: &dyn Fn(&str) -> Option<String>,
    ) -> ModelContextLookup {
        self.0.lookup_model_context(model_id, read_cache)
    }
}

fn with_permissions(mut catalog: VendorCatalog) -> VendorCatalog {
    catalog.permission_modes = permission_modes_for(Vendor::Grok);
    catalog.permission_presets = default_presets(Vendor::Grok);
    catalog
}
