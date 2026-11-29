//! The catalog adapters in `default_catalog_registry` (#635, FerroHost phase 2): Claude,
//! Antigravity, Grok and the `local` engines (Ollama and Lemonade). Model ids are pinned to the lists FerroDeck (`ChatPane.tsx`
//! `getVendorModelOptions`) and the Hub (`discovery.rs` default model lists) offer today.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use fl_core::vendor_adapter::{
    Catalog, CatalogContext, CatalogSource, ColourToken, ModelOption, Provenance,
    VendorAdapterError, VendorCatalog,
};
use fl_vendor_adapters::default_catalog_registry;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/grok/models_cache.json"
);

fn adapter(vendor: &str) -> Arc<dyn Catalog> {
    default_catalog_registry()
        .lookup(vendor)
        .unwrap_or_else(|| panic!("no catalog adapter for {vendor}"))
}

fn no_env(_: &str) -> Option<OsString> {
    None
}

fn catalog_in(vendor: &str, home: &Path) -> Result<VendorCatalog, VendorAdapterError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    adapter(vendor).catalog(&CatalogContext::new(Some(home), &no_env, deadline))
}

fn ids(catalog: &VendorCatalog) -> Vec<&str> {
    catalog.models.iter().map(|m| m.id.as_str()).collect()
}

fn effort_ids(model: &ModelOption) -> Vec<&str> {
    model.efforts.iter().map(|e| e.id.as_str()).collect()
}

fn postures(catalog: &VendorCatalog) -> Vec<(&'static str, bool)> {
    catalog
        .permission_modes
        .iter()
        .map(|m| (m.posture.as_str(), m.is_default))
        .collect()
}

#[test]
fn registry_holds_every_vendor_with_todays_labels_and_colours() {
    let registry = default_catalog_registry();
    let listed: Vec<_> = registry
        .iter()
        .map(|a| {
            let descriptor = a.descriptor();
            (a.vendor_id(), descriptor.label, descriptor.colour)
        })
        .collect();
    assert_eq!(
        listed,
        [
            (
                "antigravity",
                "Google Antigravity".into(),
                ColourToken::Violet
            ),
            ("claude", "Claude Code CLI".into(), ColourToken::Orange),
            ("grok", "xAI Grok".into(), ColourToken::Amber),
            ("local", "Local models".into(), ColourToken::Slate),
        ]
    );
}

#[test]
fn only_grok_reads_vendor_files() {
    // The Grok CLI rewrites its model cache at any time, so the Hub reads it again. The
    // Claude and Antigravity catalogs are built in.
    assert!(adapter("grok").reads_vendor_files());
    assert!(!adapter("claude").reads_vendor_files());
    assert!(!adapter("antigravity").reads_vendor_files());
    // The local engines are asked over HTTP; no file is read.
    assert!(!adapter("local").reads_vendor_files());
}

#[test]
fn every_built_in_catalog_is_valid_and_built_in() {
    for adapter in default_catalog_registry().iter() {
        let catalog = adapter.built_in();
        catalog
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", adapter.vendor_id()));
        assert_eq!(catalog.models_source, Provenance::built_in());
        assert_eq!(catalog.permission_source, Provenance::built_in());
        // Without asking the engines, the local adapter cannot know any installed model.
        assert_eq!(
            catalog.models.is_empty(),
            adapter.vendor_id() == "local",
            "{}",
            adapter.vendor_id()
        );
        assert!(
            catalog
                .models
                .iter()
                .all(|m| m.label.is_none() && !m.is_default),
            "{}: today's lists show bare ids and name no default model",
            adapter.vendor_id()
        );
        assert!(
            catalog
                .models
                .iter()
                .all(|m| m.efforts.iter().all(|e| e.label.is_none())),
            "{}",
            adapter.vendor_id()
        );
    }
}

#[test]
fn claude_built_in_matches_todays_lists() {
    let claude = adapter("claude");
    let catalog = claude.built_in();
    assert_eq!(
        ids(&catalog),
        ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-4-5"]
    );
    let windows: Vec<_> = catalog.models.iter().map(|m| m.context_window).collect();
    assert_eq!(windows, [Some(1_000_000), Some(1_000_000), Some(200_000)]);
    let efforts: Vec<_> = catalog.models.iter().map(effort_ids).collect();
    assert_eq!(
        efforts,
        [
            vec!["low", "medium", "high", "xhigh", "max"],
            vec!["low", "medium", "high", "xhigh", "max"],
            // No per-model evidence that haiku takes `xhigh` or `max`.
            vec!["low", "medium", "high"],
        ]
    );
    for model in &catalog.models {
        // No effort is sent unless chosen, so the CLI's own default applies.
        assert_eq!(model.default_effort, None);
        assert!(!model.effort_required);
        assert!(model.selectable_windows.is_empty());
    }
    assert_eq!(
        postures(&catalog),
        [
            ("ask", false),
            ("accept-edits", false),
            ("auto", true),
            ("plan", false),
            ("bypass", false)
        ]
    );
    // Built in only: a home with any files still gives the built-in catalog.
    let home = tempfile::tempdir().unwrap();
    assert_eq!(catalog_in("claude", home.path()).unwrap(), catalog);
}

#[test]
fn antigravity_built_in_requires_an_effort_except_for_the_medium_only_model() {
    let catalog = adapter("antigravity").built_in();
    assert_eq!(
        ids(&catalog),
        [
            "gemini-4-argon",
            "gemini-3.8-flash",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "gpt-oss-120b"
        ]
    );
    for model in &catalog.models {
        assert_eq!(
            model.default_effort.as_deref(),
            Some("medium"),
            "{}",
            model.id
        );
        assert_eq!(model.context_window, None, "{}", model.id);
        assert!(model.selectable_windows.is_empty(), "{}", model.id);
        if model.id == "gpt-oss-120b" {
            assert_eq!(effort_ids(model), ["medium"]);
            assert!(!model.effort_required);
        } else {
            assert_eq!(effort_ids(model), ["low", "medium", "high"], "{}", model.id);
            assert!(model.effort_required, "{}", model.id);
        }
    }
    assert_eq!(
        postures(&catalog),
        [
            ("accept-edits", false),
            ("auto", true),
            ("plan", false),
            ("bypass", false)
        ]
    );
    let home = tempfile::tempdir().unwrap();
    assert_eq!(catalog_in("antigravity", home.path()).unwrap(), catalog);
}

#[test]
fn grok_built_in_offers_no_efforts() {
    let catalog = adapter("grok").built_in();
    assert_eq!(
        ids(&catalog),
        ["grok-4.7", "grok-4.7-build-fast", "grok-4.6", "grok-4.5"]
    );
    for model in &catalog.models {
        assert!(model.efforts.is_empty(), "{}", model.id);
        assert_eq!(model.default_effort, None);
        assert!(!model.effort_required);
        assert_eq!(model.context_window, None);
        assert!(model.selectable_windows.is_empty());
    }
    assert_eq!(
        postures(&catalog),
        [
            ("ask", false),
            ("accept-edits", false),
            ("auto", true),
            ("plan", false),
            ("bypass", false)
        ]
    );
}

fn write_grok_cache(home: &Path, contents: &[u8]) -> std::path::PathBuf {
    let path = home.join(".grok/models_cache.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

#[test]
fn grok_cache_gives_visible_models_in_file_order_with_windows() {
    let home = tempfile::tempdir().unwrap();
    let path = write_grok_cache(home.path(), &fs::read(FIXTURE).unwrap());
    let mtime = UNIX_EPOCH + Duration::from_millis(1_795_000_000_123);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    let catalog = catalog_in("grok", home.path()).unwrap();
    catalog.validate().unwrap();
    assert_eq!(
        catalog.models_source,
        Provenance {
            source: CatalogSource::Cache,
            observed_at: Some(mtime),
            max_age: None,
        }
    );
    assert_eq!(catalog.permission_source, Provenance::built_in());
    // `grok-4.7-internal` is hidden; the rest keep file order, not key order.
    assert_eq!(
        ids(&catalog),
        ["grok-4.7", "grok-4.7-build-fast", "grok-4.6", "grok-4.5"]
    );
    let windows: Vec<_> = catalog
        .models
        .iter()
        .map(|m| (m.context_window, m.selectable_windows.clone()))
        .collect();
    assert_eq!(
        windows,
        [
            (Some(256_000), vec![256_000, 500_000]),
            (Some(256_000), vec![256_000, 500_000]),
            (Some(256_000), vec![256_000]),
            (None, vec![]),
        ]
    );
    assert!(catalog.models.iter().all(|m| m.efforts.is_empty()));
    assert_eq!(
        catalog.permission_modes,
        adapter("grok").built_in().permission_modes
    );
}

#[test]
fn grok_without_a_cache_or_visible_models_is_built_in() {
    let grok = adapter("grok");
    let home = tempfile::tempdir().unwrap();
    assert_eq!(catalog_in("grok", home.path()).unwrap(), grok.built_in());

    let deadline = Instant::now() + Duration::from_secs(10);
    let no_home = CatalogContext::new(None, &no_env, deadline);
    assert_eq!(grok.catalog(&no_home).unwrap(), grok.built_in());

    write_grok_cache(
        home.path(),
        br#"{"models": {"grok-x": {"info": {"hidden": true}}}}"#,
    );
    assert_eq!(catalog_in("grok", home.path()).unwrap(), grok.built_in());
}

/// A repeated model id is read as `serde_json` reads a map (and so as the Hub's discovery
/// does): the last entry's data, at the position where the id first appears.
#[test]
fn grok_cache_repeated_model_id_keeps_the_last_entry_at_the_first_position() {
    let home = tempfile::tempdir().unwrap();
    write_grok_cache(
        home.path(),
        br#"{"models": {
            "grok-b": {"info": {"context_window": 1000}},
            "grok-a": {},
            "grok-b": {"info": {"context_window": 2000, "context_windows": [4000]}},
            "grok-c": {"info": {"hidden": true}},
            "grok-c": {}
        }}"#,
    );
    let catalog = catalog_in("grok", home.path()).unwrap();
    catalog.validate().unwrap();
    assert_eq!(ids(&catalog), ["grok-b", "grok-a", "grok-c"]);
    assert_eq!(catalog.models[0].context_window, Some(2000));
    assert_eq!(catalog.models[0].selectable_windows, [2000, 4000]);

    // A later `hidden: true` hides the id, as the last entry decides.
    write_grok_cache(
        home.path(),
        br#"{"models": {"grok-a": {}, "grok-b": {}, "grok-a": {"info": {"hidden": true}}}}"#,
    );
    assert_eq!(ids(&catalog_in("grok", home.path()).unwrap()), ["grok-b"]);
}

/// `~/.grok` as a regular file reads as a missing cache: the built-in list, as discovery gives.
#[test]
fn grok_with_a_grok_file_instead_of_a_directory_is_built_in() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join(".grok"), b"not a directory").unwrap();
    let grok = adapter("grok");
    assert_eq!(catalog_in("grok", home.path()).unwrap(), grok.built_in());
}

/// A file that is not a model list is a `Protocol` error with fixed text and a kind; the
/// message never repeats file content (the Hub shows it to the Owner and logs it).
#[test]
fn grok_cache_that_is_not_a_model_list_is_an_error_without_its_content() {
    let home = tempfile::tempdir().unwrap();
    let path = "grok model cache `~/.grok/models_cache.json`";
    for (contents, problem) in [
        (
            &br#"{ "models": {"TOPSECRET-token-abc"#[..],
            "is not valid JSON",
        ),
        (b"TOPSECRET-token-abc", "is not valid JSON"),
        (br#"{"version": 2}"#, "has the wrong shape"),
        (
            br#"{"models": ["TOPSECRET-token-abc"]}"#,
            "has the wrong shape",
        ),
        (
            br#"{"models": "TOPSECRET-token-abc"}"#,
            "has the wrong shape",
        ),
    ] {
        write_grok_cache(home.path(), contents);
        let error = catalog_in("grok", home.path()).unwrap_err();
        let VendorAdapterError::Protocol { reason, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(reason, &format!("{path} {problem}"));
        assert!(!error.to_string().contains("TOPSECRET"), "{error}");
    }
}

/// One bad entry does not discard the list: a padded id is trimmed, and a blank, over-long or
/// control-character id, or a window past the JSON integer limit, is left out while the other
/// models are served from the cache.
#[test]
fn grok_cache_bad_entries_are_skipped_and_the_rest_served() {
    let home = tempfile::tempdir().unwrap();
    let long = "g".repeat(129);
    write_grok_cache(
        home.path(),
        format!(
            r#"{{"models": {{
                " grok-4.7 ": {{}},
                "": {{}},
                "{long}": {{}},
                "grok-\u001b[31m": {{}},
                "grok-4.6": {{"info": {{"context_window": 9007199254740992}}}}
            }}}}"#
        )
        .as_bytes(),
    );
    let catalog = catalog_in("grok", home.path()).unwrap();
    catalog.validate().unwrap();
    assert_eq!(catalog.models_source.source, CatalogSource::Cache);
    assert_eq!(ids(&catalog), ["grok-4.7", "grok-4.6"]);
    assert_eq!(catalog.models[1].context_window, None);
}

/// The limit is 1 MiB, the Hub discovery's `MODEL_FILE_MAX_BYTES`, so the catalog never serves
/// a cache that discovery cannot read.
#[test]
fn grok_cache_larger_than_the_limit_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let mut contents = br#"{"models": {"grok-4.7": {}}}"#.to_vec();
    contents.resize(1024 * 1024 + 1, b' ');
    write_grok_cache(home.path(), &contents);
    let error = catalog_in("grok", home.path()).unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::InvalidConfig { .. }),
        "{error:?}"
    );
    // Exactly at the limit is read.
    contents.truncate(1024 * 1024);
    write_grok_cache(home.path(), &contents);
    assert_eq!(ids(&catalog_in("grok", home.path()).unwrap()), ["grok-4.7"]);
}

#[test]
fn grok_catalog_reads_only_the_context_home_and_never_the_environment() {
    let elsewhere = tempfile::tempdir().unwrap();
    write_grok_cache(elsewhere.path(), &fs::read(FIXTURE).unwrap());
    let home = tempfile::tempdir().unwrap();
    static ENV_READS: AtomicUsize = AtomicUsize::new(0);
    let counting_env = |_: &str| -> Option<OsString> {
        ENV_READS.fetch_add(1, Ordering::SeqCst);
        Some(elsewhere.path().as_os_str().to_owned())
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let grok = adapter("grok");
    let catalog = grok
        .catalog(&CatalogContext::new(
            Some(home.path()),
            &counting_env,
            deadline,
        ))
        .unwrap();
    assert_eq!(catalog, grok.built_in());
    assert_eq!(ENV_READS.load(Ordering::SeqCst), 0);
}

#[test]
fn grok_catalog_past_its_deadline_is_a_transport_error() {
    let home = tempfile::tempdir().unwrap();
    write_grok_cache(home.path(), &fs::read(FIXTURE).unwrap());
    let past = Instant::now();
    let error = adapter("grok")
        .catalog(&CatalogContext::new(Some(home.path()), &no_env, past))
        .unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::Transport { .. }),
        "{error:?}"
    );
}

/// The local catalog asks the engines that the context settings name, never the default ports
/// here: with both engines pointed at a closed loopback port, the answer is an empty live list
/// that expires, so the Hub asks again.
#[test]
fn local_with_no_engine_running_is_an_empty_live_list() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let env = move |key: &str| -> Option<OsString> {
        match key {
            "OLLAMA_HOST" => Some(format!("127.0.0.1:{closed}").into()),
            "FL_LEMONADE_PORT" => Some(closed.to_string().into()),
            _ => None,
        }
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let local = adapter("local");
    let catalog = local
        .catalog(&CatalogContext::new(None, &env, deadline))
        .unwrap();
    catalog.validate().unwrap();
    assert!(catalog.models.is_empty());
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert_eq!(catalog.models_source.max_age, Some(Duration::from_secs(60)));
    assert_eq!(postures(&catalog), [("auto", true)]);
    assert_eq!(catalog.permission_modes, local.built_in().permission_modes);
}
