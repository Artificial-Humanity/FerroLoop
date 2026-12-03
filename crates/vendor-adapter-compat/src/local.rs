use ferrohost_adapter_local::LocalCatalogAdapter as NativeCatalog;
use fl_core::permissions::Posture;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, PermissionModeOption, Provenance,
    VendorAdapterError, VendorCatalog,
};

use crate::catalog_common::{ReportSource, log_parse_report};

/// The native local catalog with FerroLoop permissions and probe diagnostics.
#[derive(Debug)]
pub(crate) struct LocalCatalogAdapter(NativeCatalog);

impl Default for LocalCatalogAdapter {
    fn default() -> Self {
        Self(NativeCatalog::with_parse_report(|report| {
            log_parse_report("local", report, ReportSource::LiveProbe);
        }))
    }
}

impl Adapter for LocalCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        self.0.vendor_id()
    }
}

impl Catalog for LocalCatalogAdapter {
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
    // Wire accepts only Auto for launches outside the permission compiler.
    catalog.permission_modes = vec![PermissionModeOption {
        posture: Posture::Auto,
        is_default: true,
    }];
    catalog.permission_presets.clear();
    catalog.permission_source = Provenance::built_in();
    catalog
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{catalog_common::take_reports_logged, default_catalog_registry};

    #[test]
    fn the_composed_catalog_logs_the_live_probe_counts_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let accept_deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < accept_deadline,
                            "no Ollama probe connected"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept Ollama probe: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = BufReader::new(&mut stream);
            let mut line = String::new();
            while request.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"models\":[]}")
                .unwrap();
        });

        let env = |key: &str| match key {
            "OLLAMA_HOST" => Some(address.clone().into()),
            "FL_LEMONADE_HOST" => Some("127.0.0.1".into()),
            "FL_LEMONADE_PORT" => Some("0".into()),
            _ => None,
        };
        take_reports_logged();
        let adapter = default_catalog_registry().lookup("local").unwrap();
        let context = CatalogContext::new(None, &env, Instant::now() + Duration::from_secs(2));
        adapter.catalog(&context).unwrap();
        server.join().unwrap();
        assert_eq!(
            take_reports_logged(),
            [(
                "local".to_owned(),
                ReportSource::LiveProbe,
                Some("1 engine without a usable answer".to_owned()),
            )]
        );
    }
}
