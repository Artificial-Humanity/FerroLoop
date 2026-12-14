use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, FileTimes};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ferrohost_adapter_muse::{MUSE_DEFAULT_MODEL, MuseCatalogAdapter};
use ferrohost_adapter_support::catalog::ParseReport;
use ferrohost_contracts::{Adapter, Catalog, CatalogContext, ColourToken, VendorAdapterError};
use serde_json::{Value, json};

const RELATIVE_CATALOG: &str = "muse/model-catalog";

thread_local! {
    static REPORTS: RefCell<Vec<ParseReport>> = const { RefCell::new(Vec::new()) };
}

fn record_report(report: &ParseReport) {
    REPORTS.with_borrow_mut(|reports| reports.push(report.clone()));
}

fn take_reports() -> Vec<ParseReport> {
    REPORTS.with_borrow_mut(std::mem::take)
}

fn catalog_dir(root: &Path) -> std::path::PathBuf {
    let path = root.join(RELATIVE_CATALOG);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write_rows(dir: &Path, name: &str, rows: Value, seconds: u64) {
    let path = dir.join(name);
    let file = fs::File::create(path).unwrap();
    serde_json::to_writer(&file, &json!({"source": "unused", "rows": rows})).unwrap();
    file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .unwrap();
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

#[test]
fn explicit_xdg_catalog_matches_the_parent_baseline() {
    let home = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let dir = catalog_dir(data.path());
    let fallback_dir = catalog_dir(&home.path().join(".local/share"));
    write_rows(
        &fallback_dir,
        "model.json",
        json!([{"model_id": "home-model", "visibility": "visible"}]),
        1_750_000_000,
    );
    fs::write(dir.join("00-malformed.json"), "{ broken").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(dir.join("00-malformed.json"))
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_750_000_000)))
        .unwrap();
    write_rows(
        &dir,
        "20-secondary-profile.json",
        json!([{"model_id": "fixture-model", "visibility": "visible", "display_label": "ignored", "context_limit": 192000}]),
        1_750_000_000,
    );
    write_rows(
        &dir,
        "10-primary-profile.json",
        json!([
            {"model_id": MUSE_DEFAULT_MODEL, "visibility": "visible", "display_label": "Full"},
            {"model_id": " fixture-model ", "visibility": "visible", "display_label": " Label ", "is_default": true,
             "reasoning_effort_variants": [{"tier": "future"}, {"tier": "HIGH"}, "none", "low", "ultra", " LOW "]},
            {"model_id": "ASSETGEN-hidden", "visibility": "visible", "context_limit": 10},
            {"model_id": "model-Contributor", "visibility": "visible"},
            {"model_id": "fixture-model", "visibility": "hidden", "context_limit": 990000}
        ]),
        1_740_000_000,
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(fallback_dir.join("model.json"), dir.join("99-link.json")).unwrap();

    let var = |key: &str| (key == "XDG_DATA_HOME").then(|| data.path().as_os_str().to_owned());
    let cx = CatalogContext::new(Some(home.path()), &var, deadline());
    let adapter = MuseCatalogAdapter::with_parse_report(record_report);
    assert_eq!(adapter.vendor_id(), "muse");
    assert_eq!(adapter.descriptor().label, "Muse Code");
    assert_eq!(adapter.descriptor().colour, ColourToken::Cyan);
    assert!(adapter.reads_vendor_files());
    let catalog = adapter.catalog(&cx).unwrap();
    catalog.validate().unwrap();
    assert!(catalog.permission_modes.is_empty());
    assert!(catalog.permission_presets.is_empty());
    assert_eq!(
        catalog.models_source.observed_at,
        Some(UNIX_EPOCH + Duration::from_secs(1_750_000_000))
    );
    assert_eq!(catalog.models_source.max_age, None);
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.models[0].id, MUSE_DEFAULT_MODEL);
    assert!(catalog.models[0].is_default);
    let model = &catalog.models[1];
    assert_eq!(model.id, "fixture-model");
    assert_eq!(model.label.as_deref(), Some("Label"));
    assert_eq!(model.context_window, Some(192_000));
    assert!(!model.is_default);
    assert!(!model.effort_required);
    assert!(model.default_effort.is_none());
    assert!(model.selectable_windows.is_empty());
    assert_eq!(
        model
            .efforts
            .iter()
            .map(|effort| (effort.id.as_str(), effort.label.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("low", Some("Low")),
            ("high", Some("High")),
            ("future", None)
        ]
    );
    let reports = take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].hidden_rows, 3);
    assert_eq!(reports[0].skipped_efforts, 1);
    assert_eq!(reports[0].skipped_rows.len(), 1);
    assert_eq!(reports[0].skipped_files.len(), 1);
    assert_eq!(reports[0].refused_files, usize::from(cfg!(unix)));

    let relative = |_: &str| Some(OsString::from("relative"));
    let cx = CatalogContext::new(Some(home.path()), &relative, deadline());
    assert_eq!(adapter.catalog(&cx).unwrap().models[0].id, "home-model");
    take_reports();

    let cx = CatalogContext::new(None, &var, deadline());
    assert_eq!(adapter.catalog(&cx).unwrap(), adapter.built_in());
    assert!(take_reports().is_empty());
}

#[test]
fn all_unusable_is_a_clean_protocol_error_and_valid_empty_falls_back() {
    let home = tempfile::tempdir().unwrap();
    let dir = catalog_dir(&home.path().join(".local/share"));
    let env = |_: &str| None;
    let cx = CatalogContext::new(Some(home.path()), &env, deadline());
    let adapter = MuseCatalogAdapter::with_parse_report(record_report);
    let built_in = adapter.built_in();
    built_in.validate().unwrap();
    assert_eq!(
        built_in
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        [MUSE_DEFAULT_MODEL, "muse-wonder-1.0", "muse-spark-1.3"]
    );
    assert_eq!(
        built_in.models[0]
            .efforts
            .iter()
            .map(|effort| effort.id.as_str())
            .collect::<Vec<_>>(),
        ["low", "medium", "high", "xhigh"]
    );

    fs::write(dir.join("private-file-name.json"), "{ private-file-content").unwrap();
    let error = adapter.catalog(&cx).unwrap_err();
    assert_eq!(
        error.to_string(),
        "protocol error on vendor `muse`: muse model catalog `~/.local/share/muse/model-catalog` has no usable file; the first file is not valid JSON"
    );
    assert!(matches!(error, VendorAdapterError::Protocol { .. }));
    assert!(take_reports().is_empty());

    fs::write(dir.join("00-wrong-shape.json"), "[]").unwrap();
    let error = adapter.catalog(&cx).unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("the first file has the wrong shape")
    );
    assert!(take_reports().is_empty());

    write_rows(&dir, "z-empty.json", json!([]), 100);
    assert_eq!(adapter.catalog(&cx).unwrap(), built_in);
    let reports = take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].skipped_files.len(), 2);
}

#[test]
fn cache_read_honors_the_file_and_total_byte_limits() {
    const MIB: usize = 1024 * 1024;
    let home = tempfile::tempdir().unwrap();
    let dir = catalog_dir(&home.path().join(".local/share"));
    let env = |_: &str| None;
    let cx = CatalogContext::new(Some(home.path()), &env, deadline());
    let adapter = MuseCatalogAdapter::with_parse_report(record_report);

    let padded_json = |bytes| {
        let mut value = b"{\"rows\":[]}".to_vec();
        value.resize(bytes, b' ');
        value
    };
    fs::write(dir.join("00-too-large.json"), padded_json(MIB + 1)).unwrap();
    for index in 1..=4 {
        fs::write(dir.join(format!("0{index}.json")), padded_json(MIB - 32)).unwrap();
    }
    fs::write(dir.join("05-over-budget.json"), padded_json(129)).unwrap();
    fs::create_dir(dir.join("06-directory.json")).unwrap();
    write_rows(
        &dir,
        "07-still-fits.json",
        json!([{"model_id": "still-fits", "visibility": "visible"}]),
        100,
    );
    let catalog = adapter.catalog(&cx).unwrap();
    assert_eq!(catalog.models[0].id, "still-fits");
    let report = take_reports().pop().unwrap();
    assert_eq!(report.unread_files, 3);
    assert!(report.skipped_files.is_empty());
}

#[test]
fn cache_uses_only_the_first_64_utf8_json_names() {
    let home = tempfile::tempdir().unwrap();
    let dir = catalog_dir(&home.path().join(".local/share"));
    let env = |_: &str| None;
    let cx = CatalogContext::new(Some(home.path()), &env, deadline());
    let adapter = MuseCatalogAdapter::with_parse_report(record_report);
    for index in (0..66).rev() {
        write_rows(
            &dir,
            &format!("{index:02}.json"),
            json!([{"model_id": format!("model-{index:02}"), "visibility": "visible"}]),
            100,
        );
    }
    fs::write(dir.join("00-ignored.JSON"), "invalid JSON").unwrap();
    // macOS filesystems can reject invalid UTF-8 filenames at creation.
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::ffi::OsStrExt;
        fs::write(
            dir.join(std::ffi::OsStr::from_bytes(b"00-\xff.json")),
            "invalid JSON",
        )
        .unwrap();
    }
    let catalog = adapter.catalog(&cx).unwrap();
    assert_eq!(catalog.models.len(), 64);
    assert_eq!(catalog.models[0].id, "model-00");
    assert_eq!(catalog.models[63].id, "model-63");
    let report = take_reports().pop().unwrap();
    assert_eq!(report.unread_files, 2);
    assert!(report.skipped_files.is_empty());
}

#[cfg(unix)]
#[test]
fn catalog_directory_must_resolve_inside_the_selected_root() {
    let home = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(data.path().join("muse")).unwrap();
    let path = data.path().join(RELATIVE_CATALOG);
    std::os::unix::fs::symlink(outside.path(), &path).unwrap();
    let var = |_: &str| Some(data.path().as_os_str().to_owned());
    let cx = CatalogContext::new(Some(home.path()), &var, deadline());
    let adapter = MuseCatalogAdapter::default();
    let error = adapter.catalog(&cx).unwrap_err();
    assert!(matches!(error, VendorAdapterError::InvalidConfig { .. }));
    assert!(
        error
            .to_string()
            .contains("`$XDG_DATA_HOME/muse/model-catalog` resolves outside `$XDG_DATA_HOME`")
    );
    assert!(
        !error
            .to_string()
            .contains(&data.path().display().to_string())
    );
    assert!(
        !error
            .to_string()
            .contains(&outside.path().display().to_string())
    );

    fs::remove_file(&path).unwrap();
    let inside = data.path().join("real-catalog");
    fs::create_dir(&inside).unwrap();
    write_rows(
        &inside,
        "model.json",
        json!([{"model_id": "linked-directory-model", "visibility": "visible"}]),
        100,
    );
    std::os::unix::fs::symlink(&inside, &path).unwrap();
    assert_eq!(
        adapter.catalog(&cx).unwrap().models[0].id,
        "linked-directory-model"
    );
}
