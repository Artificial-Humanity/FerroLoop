use ferrohost_adapter_antigravity::AntigravityCatalogAdapter as NativeCatalog;
use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{Adapter, AdapterDescriptor, Catalog, VendorCatalog};

use crate::catalog_common::{permission_modes_for, presets_for};

/// The native built-in catalog with FerroLoop's permission postures and presets.
#[derive(Debug)]
pub(crate) struct AntigravityCatalogAdapter;

impl Adapter for AntigravityCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        NativeCatalog.vendor_id()
    }
}

impl Catalog for AntigravityCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        NativeCatalog.descriptor()
    }

    fn built_in(&self) -> VendorCatalog {
        let mut catalog = NativeCatalog.built_in();
        catalog.permission_modes = permission_modes_for(Vendor::Antigravity);
        catalog.permission_presets = presets_for(Vendor::Antigravity);
        catalog
    }
}
