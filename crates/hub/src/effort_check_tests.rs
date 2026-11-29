//! The effort check with fake catalogs in the cache: the catalog decides for the models it
//! lists, the CLI adapter for the rest, the refusal lists the allowed efforts, and the check
//! never calls or waits for a catalog adapter.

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

/// [`check_effort_for`] as spin-up calls it: a vendor with no CLI adapter takes no effort.
fn refusing(
    catalogs: Option<&CatalogCache>,
    vendor: &str,
    model: Option<&str>,
    raw: &str,
) -> Result<String, String> {
    check_effort_for(catalogs, vendor, model, raw, WithoutCliAdapter::Refuse)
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
    // The syntax check comes first, with or without a catalog.
    let cache = seeded(FAKE_VENDOR);
    assert_eq!(
        refusing(Some(&cache), FAKE_VENDOR, Some("wide"), "x y").unwrap_err(),
        EFFORT_SYNTAX
    );
}

#[test]
fn a_cached_catalog_decides_for_the_models_it_lists() {
    let cache = seeded(FAKE_VENDOR);
    let check =
        |model: &str, effort: &str| refusing(Some(&cache), FAKE_VENDOR, Some(model), effort);
    assert_eq!(check("wide", "xhigh").unwrap(), "xhigh");
    assert_eq!(check("wide", " MAX ").unwrap(), "max");
    // A window tag is not part of the id, and the id matches in any case.
    assert_eq!(check("wide[1m]", "xhigh").unwrap(), "xhigh");
    assert_eq!(check("WIDE", "low").unwrap(), "low");
    assert_eq!(
        check("narrow", "xhigh").unwrap_err(),
        "`xhigh` is not an effort of model `narrow`; allowed: low, medium, high"
    );
    assert_eq!(
        check("Narrow", "max").unwrap_err(),
        "`max` is not an effort of model `narrow`; allowed: low, medium, high"
    );
    assert_eq!(
        check("flat", "low").unwrap_err(),
        "`low` is not an effort of model `flat`; allowed: none"
    );
    // The vendor id is matched like the cache keys it: trimmed and in any case.
    assert_eq!(
        refusing(Some(&cache), " QuillFast ", Some("wide"), "max").unwrap(),
        "max"
    );
}

#[test]
fn a_catalog_refusal_wins_over_an_adapter_that_accepts_any_token() {
    // This CLI adapter accepts any plain token; the catalog lists fewer efforts.
    let vendor = "claude";
    assert!(refusing(None, vendor, Some("narrow"), "xhigh").is_ok());
    let cache = seeded(vendor);
    assert_eq!(
        refusing(Some(&cache), vendor, Some("narrow"), "xhigh").unwrap_err(),
        "`xhigh` is not an effort of model `narrow`; allowed: low, medium, high"
    );
    assert_eq!(
        refusing(Some(&cache), vendor, Some("wide"), "xhigh").unwrap(),
        "xhigh"
    );
}

#[test]
fn an_unknown_model_or_no_cached_catalog_falls_back_to_the_cli_adapter() {
    let any_token = "claude";
    let cache = seeded(any_token);
    // A model the catalog does not list (a custom id), or no model at all.
    for model in [Some("custom-model"), None] {
        assert_eq!(
            refusing(Some(&cache), any_token, model, "ultra").unwrap(),
            "ultra",
            "{model:?}"
        );
    }
    // A cache that holds nothing for the vendor, and no cache.
    let empty = CatalogCache::default();
    for catalogs in [Some(&empty), None] {
        assert_eq!(
            refusing(catalogs, any_token, Some("narrow"), "XHIGH").unwrap(),
            "xhigh"
        );
    }
    // An adapter that refuses gives its own message.
    let one_level = refusing(Some(&empty), "antigravity", Some("gpt-oss-120b"), "low");
    assert!(
        one_level
            .unwrap_err()
            .contains("only runs at thinking_level medium")
    );
    // No CLI adapter: no effort.
    for catalogs in [Some(&empty), None] {
        assert_eq!(
            refusing(catalogs, FAKE_VENDOR, Some("wide"), "high").unwrap_err(),
            "vendor `quillfast` does not support thinking_level; omit it"
        );
        // The live switch keeps the normalized effort there instead.
        assert_eq!(
            check_effort_for(
                catalogs,
                FAKE_VENDOR,
                Some("wide"),
                " Extreme ",
                WithoutCliAdapter::Keep
            )
            .unwrap(),
            "extreme"
        );
    }
    // A catalog that lists the model still decides for such a vendor, and the syntax rule holds.
    let cache = seeded(FAKE_VENDOR);
    let keep = |model: &str, raw: &str| {
        check_effort_for(
            Some(&cache),
            FAKE_VENDOR,
            Some(model),
            raw,
            WithoutCliAdapter::Keep,
        )
    };
    assert!(
        keep("narrow", "xhigh")
            .unwrap_err()
            .ends_with("allowed: low, medium, high")
    );
    assert_eq!(keep("custom", "xhigh").unwrap(), "xhigh");
    assert_eq!(keep("custom", "x y").unwrap_err(), EFFORT_SYNTAX);
}

/// A catalog adapter that counts its calls and can hold a call until it is released.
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
        FAKE_VENDOR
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
    // Nothing cached: the check falls back and starts no call.
    for _ in 0..3 {
        assert!(refusing(Some(&cache), FAKE_VENDOR, Some("narrow"), "xhigh").is_err());
    }
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    assert!(cache.peek(FAKE_VENDOR, |_| ()).is_none());

    // The endpoint's read fills the cache with one call; later checks only read it.
    cache
        .serve(adapter.clone(), inputs(), At::now(), false)
        .unwrap();
    assert!(cache.wait_idle(FAKE_VENDOR, Duration::from_secs(5)));
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    for _ in 0..3 {
        assert_eq!(
            refusing(Some(&cache), FAKE_VENDOR, Some("wide"), "xhigh").unwrap(),
            "xhigh"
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
    assert!(!cache.wait_idle(FAKE_VENDOR, Duration::from_millis(1)));

    let started = Instant::now();
    let refused = refusing(Some(&cache), FAKE_VENDOR, Some("wide"), "xhigh");
    assert!(started.elapsed() < Duration::from_secs(1));
    // No good answer is cached yet, so the vendor's (missing) CLI adapter decided.
    assert!(
        refused
            .unwrap_err()
            .contains("does not support thinking_level")
    );

    release.send(()).unwrap();
    assert!(cache.wait_idle(FAKE_VENDOR, Duration::from_secs(5)));
    assert_eq!(
        refusing(Some(&cache), FAKE_VENDOR, Some("wide"), "xhigh").unwrap(),
        "xhigh"
    );
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn an_answer_past_its_maximum_age_still_decides() {
    let cache = CatalogCache::default();
    let mut catalog = fake_catalog();
    catalog.models_source = Provenance {
        max_age: Some(Duration::from_secs(1)),
        observed_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(1)),
        ..Provenance::built_in()
    };
    cache.seed(FAKE_VENDOR, catalog, At::now());
    assert_eq!(
        refusing(Some(&cache), FAKE_VENDOR, Some("narrow"), "xhigh").unwrap_err(),
        "`xhigh` is not an effort of model `narrow`; allowed: low, medium, high"
    );
}
