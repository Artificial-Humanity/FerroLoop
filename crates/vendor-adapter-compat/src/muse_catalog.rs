use ferrohost_adapter_muse::MuseCatalogAdapter as NativeCatalog;
use fl_core::permissions::Vendor;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, Provenance, VendorAdapterError,
    VendorCatalog,
};

use crate::catalog_common::{
    ReportSource, default_presets, log_parse_report, permission_modes_for,
};

/// The native Muse catalog with FerroLoop permissions and parse diagnostics.
#[derive(Debug)]
pub(crate) struct MuseCatalogAdapter(NativeCatalog);

impl Default for MuseCatalogAdapter {
    fn default() -> Self {
        Self(NativeCatalog::with_parse_report(|report| {
            log_parse_report(Vendor::Muse.as_str(), report, ReportSource::CacheFile);
        }))
    }
}

impl Adapter for MuseCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        self.0.vendor_id()
    }
}

impl Catalog for MuseCatalogAdapter {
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
    catalog.permission_modes = permission_modes_for(Vendor::Muse);
    catalog.permission_presets = default_presets(Vendor::Muse);
    catalog.permission_source = Provenance::built_in();
    catalog
}

#[cfg(test)]
mod composition_tests {
    use std::time::{Duration, Instant};

    use fl_core::permissions::Vendor;
    use fl_core::vendor_adapter::{CatalogContext, Provenance};

    use crate::catalog_common::{
        ReportSource, default_presets, permission_modes_for, take_reports_logged,
    };
    use crate::default_catalog_registry;

    #[test]
    fn registered_muse_catalog_projects_permissions_and_logs_redacted_diagnostics() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".local/share/muse/model-catalog");
        std::fs::create_dir_all(dir.join("private-entry.json")).unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"rows":[{"model_id":"muse-wonder-1.0","visibility":"visible","is_default":true},{"model_id":"muse-wonder-full-1.0","visibility":"visible","is_default":true}]}"#,
        )
        .unwrap();

        let adapter = default_catalog_registry().lookup("muse").unwrap();
        assert!(adapter.reads_vendor_files());
        let context = CatalogContext::new(
            Some(home.path()),
            &|_| None,
            Instant::now() + Duration::from_secs(5),
        );
        take_reports_logged();
        let cached = adapter.catalog(&context).unwrap();
        for catalog in [&adapter.built_in(), &cached] {
            assert_eq!(catalog.permission_modes, permission_modes_for(Vendor::Muse));
            assert_eq!(catalog.permission_presets, default_presets(Vendor::Muse));
            assert_eq!(catalog.permission_source, Provenance::built_in());
        }
        assert_eq!(cached.models.len(), 2);
        assert!(!cached.models[0].is_default);
        assert!(cached.models[1].is_default);
        assert_eq!(
            take_reports_logged(),
            [(
                "muse".into(),
                ReportSource::CacheFile,
                Some("1 skipped files".into())
            )]
        );
    }
}
