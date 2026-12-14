use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use ferrohost_adapter_grok::GrokCatalogAdapter;
use ferrohost_adapter_support::catalog::ParseReport;
use ferrohost_contracts::{
    Catalog, CatalogContext, CatalogSource, MAX_JSON_SAFE_INTEGER, MAX_SELECTABLE_WINDOWS,
    ModelContextLookup, VendorAdapterError,
};

fn write_cache(home: &Path, text: impl AsRef<[u8]>) {
    let dir = home.join(".grok");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("models_cache.json"), text).unwrap();
}

#[test]
fn catalog_reads_native_file_order_last_values_and_hidden_models() {
    let home = tempfile::tempdir().unwrap();
    write_cache(
        home.path(),
        r#"{"models":{
            "last-alphabetically":{"info":{"context_window":4}},
            "hidden":{"info":{"hidden":true}},
            "first-alphabetically":7,
            "last-alphabetically":{"info":{"context_window":8,"context_windows":[16,8,0,1]}},
            "extra":{"info":{"default":true}}
        }}"#,
    );
    let cx = CatalogContext::new(
        Some(home.path()),
        &|_| panic!("Grok reads no environment variables"),
        Instant::now() + Duration::from_secs(2),
    );
    let grok = GrokCatalogAdapter::default();
    let catalog = grok.catalog(&cx).unwrap();
    catalog.validate().unwrap();
    assert_eq!(catalog.models_source.source, CatalogSource::Cache);
    assert!(catalog.models_source.observed_at.is_some());
    assert_eq!(catalog.models_source.max_age, None);
    assert_eq!(
        catalog
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["last-alphabetically", "first-alphabetically", "extra"]
    );
    assert_eq!(catalog.models[0].context_window, Some(8));
    assert_eq!(catalog.models[0].selectable_windows, [1, 8, 16]);
    assert_eq!(catalog.models[1].context_window, None);
    assert!(
        catalog
            .models
            .iter()
            .all(|model| !model.is_default && model.efforts.is_empty())
    );
    assert!(catalog.permission_modes.is_empty());
    assert!(catalog.permission_presets.is_empty());
    assert!(grok.reads_vendor_files());
}

#[test]
fn missing_and_empty_caches_fall_back_but_errors_are_sanitized() {
    let home = tempfile::tempdir().unwrap();
    let cx = CatalogContext::new(
        Some(home.path()),
        &|_| None,
        Instant::now() + Duration::from_secs(2),
    );
    let grok = GrokCatalogAdapter::default();
    let built_in = grok.built_in();
    assert_eq!(
        built_in
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["grok-4.7", "grok-4.7-build-fast", "grok-4.6", "grok-4.5"]
    );
    assert_eq!(grok.catalog(&cx).unwrap(), built_in);
    write_cache(home.path(), r#"{"models":{"a":{"info":{"hidden":true}}}}"#);
    assert_eq!(grok.catalog(&cx).unwrap(), built_in);

    write_cache(home.path(), r#"{"models":"private-data"}"#);
    assert_eq!(
        grok.catalog(&cx),
        Err(VendorAdapterError::Protocol {
            vendor: "grok".into(),
            reason: "grok model cache `~/.grok/models_cache.json` has the wrong shape".into(),
        })
    );
    write_cache(home.path(), vec![b' '; 1024 * 1024 + 1]);
    assert_eq!(
        grok.catalog(&cx),
        Err(VendorAdapterError::InvalidConfig {
            vendor: "grok".into(),
            reason: "`~/.grok/models_cache.json` is larger than 1048576 bytes".into(),
        })
    );
}

#[test]
fn diagnostic_sink_gets_only_successful_cache_parses() {
    use std::cell::RefCell;

    thread_local! {
        static COUNTS: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
    }
    fn record(report: &ParseReport) {
        COUNTS.with_borrow_mut(|counts| {
            counts.push((report.hidden_rows, report.invalid_context_windows));
        });
    }

    let home = tempfile::tempdir().unwrap();
    let cx = CatalogContext::new(
        Some(home.path()),
        &|_| None,
        Instant::now() + Duration::from_secs(2),
    );
    let grok = GrokCatalogAdapter::with_parse_report(record);
    grok.catalog(&cx).unwrap();
    write_cache(home.path(), "not json");
    assert!(grok.catalog(&cx).is_err());
    write_cache(
        home.path(),
        r#"{"models":{"a":{"info":{"hidden":true}},"b":{"info":{"context_window":0}}}}"#,
    );
    grok.catalog(&cx).unwrap();
    write_cache(home.path(), r#"{"models":{"a":{}}}"#);
    grok.catalog(&cx).unwrap();
    COUNTS.with_borrow(|counts| assert_eq!(counts, &[(1, 1), (0, 0)]));
}

#[cfg(unix)]
#[test]
fn catalog_refuses_final_links_and_parents_outside_home() {
    use std::os::unix::fs::symlink;

    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let cx = CatalogContext::new(
        Some(home.path()),
        &|_| None,
        Instant::now() + Duration::from_secs(2),
    );
    let grok = GrokCatalogAdapter::default();
    let target = home.path().join("real-data");
    fs::create_dir(&target).unwrap();
    let cache = target.join("models_cache.json");
    fs::write(&cache, r#"{"models":{"a":{}}}"#).unwrap();
    let grok_dir = home.path().join(".grok");
    symlink(&target, &grok_dir).unwrap();
    assert_eq!(grok.catalog(&cx).unwrap().models[0].id, "a");

    let renamed = target.join("other.json");
    fs::rename(&cache, &renamed).unwrap();
    symlink(&renamed, &cache).unwrap();
    assert_eq!(
        grok.catalog(&cx),
        Err(VendorAdapterError::InvalidConfig {
            vendor: "grok".into(),
            reason: "`~/.grok/models_cache.json` is a symbolic link; vendor cache links are not followed".into(),
        })
    );

    fs::remove_file(&grok_dir).unwrap();
    symlink(elsewhere.path(), &grok_dir).unwrap();
    assert_eq!(
        grok.catalog(&cx),
        Err(VendorAdapterError::InvalidConfig {
            vendor: "grok".into(),
            reason:
                "the directory of `~/.grok/models_cache.json` resolves outside the home directory"
                    .into(),
        })
    );
}

#[test]
fn context_evidence_preserves_exact_match_and_uncapped_positive_windows() {
    let windows: Vec<u64> = (1..=MAX_SELECTABLE_WINDOWS as u64 + 5).rev().collect();
    let text = format!(
        r#"{{"models":{{"Grok":{{"info":{{"context_window":12}}}},"Grok":{{"info":{{"hidden":true,"context_window":{},"context_windows":[{},0,-1,1,1,"32"]}}}},"no-info":{{}},"empty":{{"info":null}}}}}}"#,
        MAX_JSON_SAFE_INTEGER + 1,
        windows
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    let grok = GrokCatalogAdapter::default();
    let lookup = |id| {
        grok.lookup_model_context(id, &|name| {
            assert_eq!(name, "models_cache.json");
            Some(text.clone())
        })
    };
    assert_eq!(
        lookup("Grok"),
        ModelContextLookup::Found {
            window: Some(MAX_JSON_SAFE_INTEGER + 1),
            offered: (1..=MAX_SELECTABLE_WINDOWS as u64 + 5).collect(),
        }
    );
    assert_eq!(lookup("grok"), ModelContextLookup::Absent);
    assert_eq!(lookup("Grok "), ModelContextLookup::Absent);
    assert_eq!(lookup("no-info"), ModelContextLookup::Unreadable);
    assert_eq!(
        lookup("empty"),
        ModelContextLookup::Found {
            window: None,
            offered: vec![],
        }
    );
    assert_eq!(
        grok.lookup_model_context("Grok", &|_| None),
        ModelContextLookup::Unreadable
    );
    assert_eq!(
        grok.lookup_model_context("Grok", &|_| Some(r#"{"models":null}"#.to_owned())),
        ModelContextLookup::Absent
    );
    assert_eq!(
        grok.lookup_model_context("Grok", &|_| Some("not JSON".to_owned())),
        ModelContextLookup::Unreadable
    );
}
