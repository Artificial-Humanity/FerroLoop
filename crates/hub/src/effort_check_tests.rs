//! The effort check with fake catalogs in the cache: the catalog only adds efforts to what the
//! CLI adapter (and, for the live switch, the old fixed list) accepts; the refusals still come
//! from the adapter; and the check never calls or waits for a catalog adapter.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fl_core::VendorAdapterError;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, Provenance, VendorCatalog,
};

use super::*;
use crate::vendors_api::{At, CatalogCache, CatalogInputs};

/// A made-up vendor with no CLI adapter.
const FAKE_VENDOR: &str = "quillfast";

/// A vendor whose CLI adapter refuses every effort.
const NO_EFFORT_VENDOR: &str = "grok";

/// A vendor whose CLI adapter accepts any plain token.
const ANY_TOKEN_VENDOR: &str = "claude";

/// `wide` takes five efforts, `narrow` three, `flat` none.
const MODELS: &[(&str, &[&str])] = &[
    ("wide", &["low", "medium", "high", "xhigh", "max"]),
    ("narrow", &["low", "medium", "high"]),
    ("flat", &[]),
];

fn fake_catalog() -> VendorCatalog {
    test_catalog(MODELS)
}

fn seeded(vendor: &str) -> CatalogCache {
    test_cache(vendor, MODELS)
}

/// [`check_effort_for`] as spin-up and remodel call it.
fn launch(
    catalogs: Option<&CatalogCache>,
    vendor: &str,
    model: Option<&str>,
    raw: &str,
) -> Result<String, String> {
    check_effort_for(catalogs, vendor, model, raw, EffortPath::Launch)
}

/// [`check_effort_for`] as the live model switch calls it.
fn live(
    catalogs: Option<&CatalogCache>,
    vendor: &str,
    model: Option<&str>,
    raw: &str,
) -> Result<String, String> {
    check_effort_for(catalogs, vendor, model, raw, EffortPath::LiveSwitch)
}

#[test]
fn the_effort_is_trimmed_lowercased_and_a_plain_token() {
    assert_eq!(normalize_effort(" XHigh ").unwrap(), "xhigh");
    assert_eq!(normalize_effort("high\n").unwrap(), "high");
    for bad in [
        "",
        "   ",
        "-high",
        "two words",
        "x".repeat(65).as_str(),
        "hi;gh",
    ] {
        assert_eq!(normalize_effort(bad).unwrap_err(), EFFORT_SYNTAX, "{bad:?}");
    }
    // The syntax check comes first on both paths, with or without a catalog or an adapter.
    for vendor in [FAKE_VENDOR, ANY_TOKEN_VENDOR] {
        let cache = seeded(vendor);
        for path in [EffortPath::Launch, EffortPath::LiveSwitch] {
            assert_eq!(
                check_effort_for(Some(&cache), vendor, Some("wide"), "x y", path).unwrap_err(),
                EFFORT_SYNTAX
            );
        }
    }
}

#[test]
fn at_launch_the_catalog_adds_to_what_the_adapter_accepts() {
    let cache = seeded(NO_EFFORT_VENDOR);
    let check =
        |model: &str, effort: &str| launch(Some(&cache), NO_EFFORT_VENDOR, Some(model), effort);
    // The adapter refuses every effort; the catalog lists these for the model.
    assert_eq!(check("wide", "xhigh").unwrap(), "xhigh");
    assert_eq!(check("wide", " MAX ").unwrap(), "max");
    // A window tag is not part of the id, and the id matches in any case.
    assert_eq!(check("wide[1m]", "xhigh").unwrap(), "xhigh");
    assert_eq!(check("WIDE", "low").unwrap(), "low");
    // The vendor id is matched like the cache keys it: trimmed and in any case.
    assert_eq!(
        launch(Some(&cache), " Grok ", Some("wide"), "max").unwrap(),
        "max"
    );
    // When the catalog does not list the effort, the adapter's refusal is the answer, as before.
    let adapter_says = launch(None, NO_EFFORT_VENDOR, Some("narrow"), "xhigh").unwrap_err();
    assert_eq!(
        adapter_says,
        "vendor `grok` does not support thinking_level; omit it"
    );
    for (model, effort) in [("narrow", "xhigh"), ("flat", "low"), ("custom", "high")] {
        assert_eq!(
            check(model, effort).unwrap_err(),
            adapter_says,
            "{model} {effort}"
        );
    }
}

#[test]
fn a_catalog_effort_in_another_case_is_kept_lowercase() {
    // The catalog spells the efforts `High` and `XHigh`; the Hub stores and passes `high` and
    // `xhigh`, as it does for an effort the adapter or the old list accepts.
    let cache = test_cache(NO_EFFORT_VENDOR, &[("cased", &["High", "XHigh"])]);
    for raw in ["high", "High", " HIGH "] {
        assert_eq!(
            launch(Some(&cache), NO_EFFORT_VENDOR, Some("cased"), raw).unwrap(),
            "high"
        );
    }
    for path in [EffortPath::Launch, EffortPath::LiveSwitch] {
        assert_eq!(
            check_effort_for(Some(&cache), NO_EFFORT_VENDOR, Some("cased"), "XHIGH", path).unwrap(),
            "xhigh"
        );
    }
}

#[test]
fn at_launch_the_catalog_never_refuses_what_the_adapter_accepts() {
    // Every effort the adapter accepts with no cache still passes with a catalog that lists the
    // model with fewer efforts, or with none.
    let cache = seeded(ANY_TOKEN_VENDOR);
    for model in ["narrow", "flat", "custom-model"] {
        for effort in ["xhigh", "MAX", "ultra"] {
            let lower = effort.to_ascii_lowercase();
            assert_eq!(
                launch(None, ANY_TOKEN_VENDOR, Some(model), effort).unwrap(),
                lower
            );
            assert_eq!(
                launch(Some(&cache), ANY_TOKEN_VENDOR, Some(model), effort).unwrap(),
                lower,
                "{model} {effort}"
            );
        }
    }
    assert_eq!(
        launch(Some(&cache), ANY_TOKEN_VENDOR, None, "ultra").unwrap(),
        "ultra"
    );

    // An adapter that refuses gives its own message, catalog or not.
    let one_level = seeded("antigravity");
    for catalogs in [Some(&one_level), None] {
        assert_eq!(
            launch(catalogs, "antigravity", Some("gpt-oss-120b"), "low").unwrap_err(),
            "model gpt-oss-120b only runs at thinking_level medium, not `low`"
        );
    }
}

#[test]
fn at_launch_a_vendor_without_a_cli_adapter_takes_no_effort() {
    // As before: nothing applies the effort at launch, also when a catalog lists it.
    let cache = seeded(FAKE_VENDOR);
    for catalogs in [Some(&cache), None] {
        assert_eq!(
            launch(catalogs, FAKE_VENDOR, Some("wide"), "high").unwrap_err(),
            "vendor `quillfast` does not support thinking_level; omit it"
        );
    }
}

#[test]
fn the_live_switch_accepts_the_catalog_the_adapter_or_the_old_list() {
    let cache = seeded(NO_EFFORT_VENDOR);
    let check =
        |model: &str, effort: &str| live(Some(&cache), NO_EFFORT_VENDOR, Some(model), effort);
    // The old list passes for every model, also one whose catalog lists no effort.
    for model in ["wide", "narrow", "flat", "custom"] {
        for effort in ["low", "Medium", " HIGH "] {
            assert_eq!(
                check(model, effort).unwrap(),
                effort.trim().to_ascii_lowercase(),
                "{model} {effort}"
            );
        }
    }
    // The catalog adds efforts for the models it lists.
    assert_eq!(check("wide", "XHIGH").unwrap(), "xhigh");
    assert_eq!(check("wide[1m]", "max").unwrap(), "max");
    // The CLI adapter adds efforts too.
    assert_eq!(
        live(None, ANY_TOKEN_VENDOR, Some("narrow"), "ultra").unwrap(),
        "ultra"
    );
    let one_level = seeded("antigravity");
    assert_eq!(
        live(Some(&one_level), "antigravity", Some("gpt-oss-120b"), "low").unwrap(),
        "low"
    );

    // Refused only when all three say no. A listed model names the efforts the switch accepts:
    // the catalog's, then the old list.
    assert_eq!(
        check("narrow", "xhigh").unwrap_err(),
        "`xhigh` is not an effort of model `narrow`; allowed: low, medium, high"
    );
    assert_eq!(
        check("flat", "max").unwrap_err(),
        "`max` is not an effort of model `flat`; allowed: low, medium, high"
    );
    let mut catalog = fake_catalog();
    catalog.models[1].efforts.remove(0);
    let medium_high = CatalogCache::default();
    medium_high.seed(NO_EFFORT_VENDOR, catalog, At::now());
    assert_eq!(
        live(Some(&medium_high), NO_EFFORT_VENDOR, Some("narrow"), "max").unwrap_err(),
        "`max` is not an effort of model `narrow`; allowed: medium, high, low"
    );
    // A model the catalog does not list, or no cached catalog: the old text.
    for catalogs in [Some(&cache), None] {
        assert_eq!(
            live(catalogs, NO_EFFORT_VENDOR, Some("custom"), "xhigh").unwrap_err(),
            "must be one of low, medium, high"
        );
    }
}

#[test]
fn the_live_switch_keeps_any_token_on_a_route_without_a_cli_adapter() {
    let cache = seeded(FAKE_VENDOR);
    for catalogs in [Some(&cache), None] {
        assert_eq!(
            live(catalogs, FAKE_VENDOR, Some("narrow"), " Extreme ").unwrap(),
            "extreme"
        );
        assert_eq!(
            live(catalogs, FAKE_VENDOR, Some("narrow"), "x y").unwrap_err(),
            EFFORT_SYNTAX
        );
    }
}

/// A catalog adapter for [`NO_EFFORT_VENDOR`] that counts its calls and can hold a call until
/// it is released.
struct Counting {
    calls: AtomicUsize,
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl std::fmt::Debug for Counting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Counting")
    }
}

impl Adapter for Counting {
    fn vendor_id(&self) -> &'static str {
        NO_EFFORT_VENDOR
    }
}

impl Catalog for Counting {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Fake".into(),
            colour: ColourToken::Teal,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        fake_catalog()
    }

    fn catalog(&self, _cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(release) = self.hold.lock().unwrap().take() {
            let _ = release.recv();
        }
        Ok(fake_catalog())
    }
}

fn counting(hold: Option<std::sync::mpsc::Receiver<()>>) -> Arc<Counting> {
    Arc::new(Counting {
        calls: AtomicUsize::new(0),
        hold: Mutex::new(hold),
    })
}

fn inputs() -> CatalogInputs {
    CatalogInputs {
        home: None,
        read_env: false,
    }
}

#[test]
fn the_check_never_calls_a_catalog_adapter() {
    let adapter = counting(None);
    let cache = Arc::new(CatalogCache::with_wait(Duration::from_secs(5)));
    // Nothing cached: the CLI adapter refuses, and the check starts no call.
    for _ in 0..3 {
        assert!(launch(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh").is_err());
        assert!(live(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh").is_err());
    }
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    assert!(cache.peek(NO_EFFORT_VENDOR, |_| ()).is_none());

    // The endpoint's read fills the cache with one call; later checks only read it.
    cache
        .serve(adapter.clone(), inputs(), At::now(), false)
        .unwrap();
    assert!(cache.wait_idle(NO_EFFORT_VENDOR, Duration::from_secs(5)));
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    for _ in 0..3 {
        assert_eq!(
            launch(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh").unwrap(),
            "xhigh"
        );
        assert_eq!(
            live(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "max").unwrap(),
            "max"
        );
    }
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn the_check_does_not_wait_for_a_call_in_flight() {
    let (release, hold) = std::sync::mpsc::channel();
    let adapter = counting(Some(hold));
    let cache = Arc::new(CatalogCache::with_wait(Duration::from_millis(20)));
    // The first read gets the built-in answer after its short wait; the call stays in flight.
    let served = cache
        .serve(adapter.clone(), inputs(), At::now(), false)
        .unwrap();
    assert!(served.stale);
    assert!(!cache.wait_idle(NO_EFFORT_VENDOR, Duration::from_millis(1)));

    let started = Instant::now();
    let refused = launch(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh");
    assert!(started.elapsed() < Duration::from_secs(1));
    // No good answer is cached yet, so the vendor's CLI adapter decided.
    assert!(
        refused
            .unwrap_err()
            .contains("does not support thinking_level")
    );

    release.send(()).unwrap();
    assert!(cache.wait_idle(NO_EFFORT_VENDOR, Duration::from_secs(5)));
    assert_eq!(
        launch(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh").unwrap(),
        "xhigh"
    );
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn an_answer_past_its_maximum_age_still_counts() {
    let cache = CatalogCache::default();
    let mut catalog = fake_catalog();
    catalog.models_source = Provenance {
        max_age: Some(Duration::from_secs(1)),
        observed_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(1)),
        ..Provenance::built_in()
    };
    cache.seed(NO_EFFORT_VENDOR, catalog, At::now());
    assert_eq!(
        launch(Some(&cache), NO_EFFORT_VENDOR, Some("wide"), "xhigh").unwrap(),
        "xhigh"
    );
}
