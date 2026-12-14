use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferrohost_adapter_codex::CodexCatalogAdapter;
use ferrohost_adapter_support::cache::MAX_CACHE_FILE_BYTES;
use ferrohost_adapter_support::catalog::ParseReport;
use ferrohost_contracts::{
    Adapter, Catalog, CatalogContext, CatalogSource, ColourToken, ModelOption, Provenance,
    VendorAdapterError, VendorCatalog,
};

const FIXTURE: &[u8] = include_bytes!("fixtures/models_cache.json");

fn write_codex_cache(home: &Path, contents: &[u8]) -> PathBuf {
    let path = home.join(".codex/models_cache.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

fn set_mtime(path: &Path, at: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn no_env(_: &str) -> Option<OsString> {
    None
}

fn context(home: Option<&Path>) -> CatalogContext<'_> {
    CatalogContext::new(home, &no_env, Instant::now() + Duration::from_secs(10))
}

fn catalog_in(home: &Path) -> Result<VendorCatalog, VendorAdapterError> {
    CodexCatalogAdapter::default().catalog(&context(Some(home)))
}

fn ids(catalog: &VendorCatalog) -> Vec<&str> {
    catalog
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect()
}

fn effort_ids(model: &ModelOption) -> Vec<&str> {
    model
        .efforts
        .iter()
        .map(|effort| effort.id.as_str())
        .collect()
}

#[test]
fn built_in_models_keep_the_display_order_and_vendor_default() {
    let codex = CodexCatalogAdapter::default();
    assert_eq!(codex.vendor_id(), "codex");
    assert_eq!(codex.descriptor().label, "OpenAI Codex");
    assert_eq!(codex.descriptor().colour, ColourToken::Teal);
    assert!(codex.reads_vendor_files());
    let catalog = codex.built_in();
    catalog.validate().unwrap();
    assert_eq!(
        ids(&catalog),
        [
            "gpt-6.1-terra",
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna"
        ]
    );
    for model in &catalog.models {
        assert!(!model.is_default);
        assert_eq!(effort_ids(model), ["low", "medium", "high", "xhigh"]);
        assert_eq!(model.default_effort, None);
        assert!(!model.effort_required);
        assert_eq!(model.context_window, None);
        assert!(model.selectable_windows.is_empty());
    }
    assert_eq!(catalog.models_source, Provenance::built_in());
    assert!(catalog.permission_modes.is_empty());
    assert!(catalog.permission_presets.is_empty());
    assert_eq!(catalog.permission_source, Provenance::built_in());
}

#[test]
fn codex_cache_gives_listed_models_in_cache_order_observed_at_fetch_time() {
    let home = tempfile::tempdir().unwrap();
    let path = write_codex_cache(home.path(), FIXTURE);
    set_mtime(&path, UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let catalog = catalog_in(home.path()).unwrap();
    catalog.validate().unwrap();
    // The fixture's `fetched_at` is 2026-11-28T12:00:00.123456789Z; provenance keeps it to
    // the nanosecond within the millisecond limit.
    let fetched = UNIX_EPOCH + Duration::new(1_795_867_200, 123_456_789);
    assert_eq!(
        catalog.models_source,
        Provenance {
            source: CatalogSource::Cache,
            observed_at: Some(fetched),
            max_age: None,
        }
    );
    assert_eq!(catalog.permission_source, Provenance::built_in());
    assert_eq!(
        ids(&catalog),
        ["gpt-9-sol", "gpt-9-astra", "gpt-8-luna", "gpt-8-terra"]
    );
    assert!(catalog.models.iter().all(|m| !m.is_default));
    assert!(catalog.permission_modes.is_empty());
    assert!(catalog.permission_presets.is_empty());
}

/// Without a `fetched_at` (or with one that is not a time), the file modification time is used.
#[test]
fn codex_cache_without_a_fetch_time_is_observed_at_the_file_time() {
    let home = tempfile::tempdir().unwrap();
    let mtime = UNIX_EPOCH + Duration::from_millis(1_795_000_000_123);
    for contents in [
        &br#"{"models": [{"slug": "gpt-x", "visibility": "list"}]}"#[..],
        br#"{"fetched_at": "yesterday", "models": [{"slug": "gpt-x", "visibility": "list"}]}"#,
        br#"{"fetched_at": "1969-12-31T23:59:59.999999999Z", "models": [{"slug": "gpt-x", "visibility": "list"}]}"#,
    ] {
        let path = write_codex_cache(home.path(), contents);
        set_mtime(&path, mtime);
        let catalog = catalog_in(home.path()).unwrap();
        catalog.validate().unwrap();
        assert_eq!(ids(&catalog), ["gpt-x"]);
        assert_eq!(catalog.models_source.observed_at, Some(mtime));
        assert_eq!(catalog.models_source.max_age, None);
    }
}

#[test]
fn codex_without_a_cache_or_listed_models_is_built_in() {
    let codex = CodexCatalogAdapter::default();
    let home = tempfile::tempdir().unwrap();
    assert_eq!(catalog_in(home.path()).unwrap(), codex.built_in());

    let deadline = Instant::now() + Duration::from_secs(10);
    let no_home = CatalogContext::new(None, &no_env, deadline);
    assert_eq!(codex.catalog(&no_home).unwrap(), codex.built_in());

    write_codex_cache(
        home.path(),
        br#"{"models": [{"slug": "gpt-x", "visibility": "hide"}, {"slug": "gpt-y"}]}"#,
    );
    assert_eq!(catalog_in(home.path()).unwrap(), codex.built_in());
    write_codex_cache(home.path(), br#"{"models": []}"#);
    assert_eq!(catalog_in(home.path()).unwrap(), codex.built_in());
}

#[test]
fn codex_cache_that_is_not_a_model_list_is_an_error_without_its_content() {
    let home = tempfile::tempdir().unwrap();
    let path = "codex model cache `~/.codex/models_cache.json`";
    for (contents, problem) in [
        (
            &br#"{"models": [{"slug": "TOPSECRET-token-abc"#[..],
            "is not valid JSON",
        ),
        (b"TOPSECRET-token-abc", "is not valid JSON"),
        (
            br#"{"version": "TOPSECRET-token-abc"}"#,
            "has the wrong shape",
        ),
        (
            br#"{"models": {"TOPSECRET-token-abc": 1}}"#,
            "has the wrong shape",
        ),
        (br#"["TOPSECRET-token-abc"]"#, "has the wrong shape"),
    ] {
        write_codex_cache(home.path(), contents);
        let error = catalog_in(home.path()).unwrap_err();
        let VendorAdapterError::Protocol { reason, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(reason, &format!("{path} {problem}"));
        assert!(!error.to_string().contains("TOPSECRET"), "{error}");
    }
}

#[test]
fn codex_cache_larger_than_the_limit_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let mut contents = br#"{"models": [{"slug": "gpt-x", "visibility": "list"}]}"#.to_vec();
    contents.resize(MAX_CACHE_FILE_BYTES as usize + 1, b' ');
    write_codex_cache(home.path(), &contents);
    let error = catalog_in(home.path()).unwrap_err();
    assert_eq!(
        error,
        VendorAdapterError::InvalidConfig {
            vendor: "codex".to_owned(),
            reason: format!(
                "`~/.codex/models_cache.json` is larger than {MAX_CACHE_FILE_BYTES} bytes"
            ),
        }
    );
    contents.truncate(MAX_CACHE_FILE_BYTES as usize);
    write_codex_cache(home.path(), &contents);
    assert_eq!(ids(&catalog_in(home.path()).unwrap()), ["gpt-x"]);
}

#[cfg(unix)]
#[test]
fn codex_cache_that_is_a_symbolic_link_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join("real.json");
    fs::write(&real, FIXTURE).unwrap();
    fs::create_dir(home.path().join(".codex")).unwrap();
    std::os::unix::fs::symlink(&real, home.path().join(".codex/models_cache.json")).unwrap();
    let error = catalog_in(home.path()).unwrap_err();
    let VendorAdapterError::InvalidConfig { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        reason,
        "`~/.codex/models_cache.json` is a symbolic link; vendor cache links are not followed"
    );
}

/// `CODEX_HOME` is not read: the Hub's discovery reads `~/.codex` for the model list.
#[test]
fn codex_catalog_ignores_codex_home() {
    let elsewhere = tempfile::tempdir().unwrap();
    write_codex_cache(elsewhere.path(), FIXTURE);
    let home = tempfile::tempdir().unwrap();
    let codex_home = elsewhere.path().join(".codex");
    let env = move |key: &str| (key == "CODEX_HOME").then(|| codex_home.as_os_str().to_owned());
    let deadline = Instant::now() + Duration::from_secs(10);
    let codex = CodexCatalogAdapter::default();
    let catalog = codex
        .catalog(&CatalogContext::new(Some(home.path()), &env, deadline))
        .unwrap();
    assert_eq!(catalog, codex.built_in());
}

#[test]
fn codex_cache_normalizes_an_offset_fetch_time() {
    let home = tempfile::tempdir().unwrap();
    write_codex_cache(
        home.path(),
        br#"{"fetched_at": "1970-01-01T05:30:00.123456789+05:30", "models": [
            {"slug": "gpt-x", "visibility": "list"}
        ]}"#,
    );
    let catalog = catalog_in(home.path()).unwrap();
    assert_eq!(
        catalog.models_source.observed_at,
        Some(UNIX_EPOCH + Duration::from_nanos(123_456_789))
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn codex_cache_omits_a_pre_epoch_mtime() {
    let home = tempfile::tempdir().unwrap();
    let path = write_codex_cache(
        home.path(),
        br#"{"models": [{"slug": "gpt-x", "visibility": "list"}]}"#,
    );
    set_mtime(&path, UNIX_EPOCH - Duration::from_secs(1));
    let catalog = catalog_in(home.path()).unwrap();
    assert_eq!(catalog.models_source.source, CatalogSource::Cache);
    assert_eq!(catalog.models_source.observed_at, None);
}

#[test]
fn diagnostics_report_every_parsed_cache_even_when_falling_back() {
    thread_local! {
        static REPORTS: RefCell<Vec<ParseReport>> = const { RefCell::new(Vec::new()) };
    }
    let codex = CodexCatalogAdapter::with_parse_report(|report| {
        REPORTS.with_borrow_mut(|reports| reports.push(report.clone()));
    });
    let home = tempfile::tempdir().unwrap();
    let cx = context(Some(home.path()));

    assert_eq!(codex.catalog(&cx).unwrap(), codex.built_in());
    write_codex_cache(home.path(), &[b' '; MAX_CACHE_FILE_BYTES as usize + 1]);
    assert!(matches!(
        codex.catalog(&cx),
        Err(VendorAdapterError::InvalidConfig { .. })
    ));
    write_codex_cache(home.path(), br#"{"models": "malformed"}"#);
    assert!(matches!(
        codex.catalog(&cx),
        Err(VendorAdapterError::Protocol { .. })
    ));
    REPORTS.with_borrow(|reports| assert!(reports.is_empty()));

    write_codex_cache(
        home.path(),
        br#"{"fetched_at": "invalid", "models": [
            {"slug": "gpt-private", "visibility": "hide"},
            {"visibility": "list"}
        ]}"#,
    );
    assert_eq!(codex.catalog(&cx).unwrap(), codex.built_in());
    write_codex_cache(home.path(), br#"{"models": []}"#);
    assert_eq!(codex.catalog(&cx).unwrap(), codex.built_in());
    REPORTS.with_borrow(|reports| {
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].hidden_rows, 1);
        assert_eq!(reports[0].skipped_rows.len(), 1);
        assert!(reports[0].invalid_fetched_at);
        assert_eq!(reports[1], ParseReport::default());
    });
}
